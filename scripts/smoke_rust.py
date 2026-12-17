"""Rust 单二进制便携包冒烟（RA3，ADR-0011）：隔离解包 → 启动 → 就绪 →
API/前端断言 → 停止 → 清理。对齐 smoke_portable.py 的判定口径，但目标形态
是 labsentinel-server.exe（无嵌入式 Python，无安装器）。

用法: python scripts/smoke_rust.py --zip <labsentinel-rust-*.zip> [--timeout 90]
      python scripts/smoke_rust.py --install-dir <安装目录> [--timeout 90]
退出码 0 = 全部 PASS。失败自动保留现场（--keep 可强制保留）。
"""
import argparse
import hashlib
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
from datetime import datetime
from pathlib import Path
from contextlib import closing

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
from prepare_rust_assets import PORTABLE_MODEL_ASSETS, valid_model_asset

CREATE_NO_WINDOW = 0x0800_0000 if sys.platform == "win32" else 0
DEVNULL = subprocess.DEVNULL


def format_error(error: BaseException) -> str:
    import urllib.error

    if isinstance(error, urllib.error.HTTPError):
        body = ""
        try:
            raw = error.read()
            if isinstance(raw, bytes):
                body = raw.decode("utf-8", "replace").strip()
            elif raw:
                body = str(raw).strip()
        except OSError:
            body = ""
        url = getattr(error, "url", "") or getattr(error, "filename", "") or ""
        snippet = body[:300]
        return f"HTTP {error.code} {url}: {snippet}" if snippet else f"HTTP {error.code} {url} ({error.reason})"
    return str(error)


def http_get(url: str, timeout: float = 10.0) -> tuple[int, bytes]:
    import http.client
    import urllib.error
    import urllib.request

    transient = (ConnectionAbortedError, ConnectionResetError, http.client.RemoteDisconnected, TimeoutError, urllib.error.URLError)
    attempts = 3 if timeout >= 2.0 else 1
    op = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    for attempt in range(attempts):
        req = urllib.request.Request(url)
        try:
            # 回环绝不走系统代理（与 smoke_portable 同口径）
            with op.open(req, timeout=timeout) as r:
                return r.status, r.read()
        except urllib.error.HTTPError:
            raise
        except transient as err:
            if attempt + 1 >= attempts:
                raise OSError(f"GET {url}: {err}") from err
            time.sleep(0.3)
    raise RuntimeError("unreachable")


def http_post(url: str, obj: dict | None = None, timeout: float = 15.0, *, method: str = "POST") -> tuple[int, bytes]:
    import http.client
    import urllib.error
    import urllib.request as _uq

    transient = (ConnectionAbortedError, ConnectionResetError, http.client.RemoteDisconnected, TimeoutError, urllib.error.URLError)
    upper_method = method.upper()
    if obj is None:
        if upper_method == "DELETE":
            payload = None
            headers = {}
        else:
            payload = b""
            headers = {"Content-Length": "0"}
    else:
        payload = json.dumps(obj).encode()
        headers = {"Content-Type": "application/json"}
    attempts = 2 if upper_method == "PUT" else 1
    op = _uq.build_opener(_uq.ProxyHandler({}))
    for attempt in range(attempts):
        req = _uq.Request(url, data=payload, headers=headers, method=upper_method)
        try:
            with op.open(req, timeout=timeout) as r:
                return r.status, r.read()
        except urllib.error.HTTPError:
            raise
        except transient as err:
            if attempt + 1 >= attempts:
                raise OSError(f"{upper_method} {url}: {err}") from err
            time.sleep(0.3)
    raise RuntimeError("unreachable")


def check_vulkan_runtime(base: str, sandbox: Path, timeout: int, mode: str) -> str:
    import urllib.error
    config = f"{base}/api/detect/config"
    runtime = json.loads(http_get(config)[1])["runtime"]
    if not runtime["vulkan_available"]:
        raise ValueError("统一双包未提供 Vulkan 运行时")
    try:
        http_post(config, {"runtime": {"backend": "cpu", "gpu_id": "auto"}}, method="PUT")
    except urllib.error.HTTPError as err:
        if err.code != 422:
            raise ValueError(f"设置裸 cpu 后端应被 422 拦截，实际 HTTP {err.code}") from err
    else:
        raise ValueError("设置裸 cpu 后端未被拒绝（LS-000 要求仅限当次知情同意兜底）")

    gpu_id = "auto" if mode == "active" else "vulkan:2147483647"
    physical = mode in ("luid", "uuid")
    has_gpu = bool((runtime.get("compute") or {}).get("gpu_available"))
    if physical:
        matched = next((adapter for adapter in runtime["adapters"]
                        if isinstance(adapter.get("gpu_id"), str)
                        and (mode != "uuid" or adapter["gpu_id"].startswith("uuid:"))
                        and adapter.get("vulkan_index") is not None
                        and adapter.get("dxgi_index") is not None), None)
        if matched is None:
            raise ValueError("找不到同时支持 Vulkan 和 DirectML 的物理显卡")
        gpu_id = matched["gpu_id"]
    http_post(config, {"runtime": {"backend": "auto_vulkan", "gpu_id": gpu_id}}, method="PUT")
    if physical:
        selected = json.loads(http_get(config)[1])["runtime"]
        if selected["gpu_id"] != gpu_id or selected["effective_adapter_index"] != matched["dxgi_index"]:
            raise ValueError(f"物理显卡设置或 DirectML 映射不一致: {gpu_id}")
    photo = ROOT / "Resources" / "acceptance" / "imgs" / "person-frame.jpg"
    source = sandbox / "vulkan-input"
    source.mkdir()
    shutil.copyfile(photo, source / "vulkan.jpg")
    _, body = http_post(f"{base}/api/cameras", {
        "name": "Vulkan 灰度验收", "type": "folder", "source": str(source), "autostart": True,
    })
    camera = json.loads(body)["id"]
    task_id = f"camera:{camera}"

    def wait_for_check(allowed_devices: set[str], photos: int, allow_pause_consent: bool = False) -> dict:
        deadline = time.monotonic() + timeout
        devices = {}
        consented = False
        while time.monotonic() < deadline:
            runtime_now = json.loads(http_get(config)[1])["runtime"]
            paused = (runtime_now.get("compute") or {}).get("paused_tasks") or []
            if allow_pause_consent and not consented and any(t.get("task_id") == task_id for t in paused):
                http_post(f"{base}/api/detect/runtime/cpu-consent", {"task_ids": [task_id], "cap_percent": 50})
                allowed_devices = allowed_devices | {"CPU"}
                consented = True
            devices = next((row for row in runtime_now["camera_devices"] if row["camera_id"] == camera), {})
            if devices.get("person") in allowed_devices and devices.get("ppe") in allowed_devices:
                _, response = http_get(f"{base}/api/folder-images?camera_id={camera}&limit={photos}")
                items = json.loads(response)["items"]
                if len(items) == photos and all(item["width"] and item["persons"] >= 1 and not item["error"] for item in items):
                    return devices
            time.sleep(0.5)
        raise ValueError(f"未证实人员和 PPE 使用 {sorted(allowed_devices)} 并完成照片识别，实际 {devices}")

    try:
        allowed = {"Vulkan(GPU)"} if mode == "active" or physical else {"Vulkan(GPU)", "DirectML(GPU)"}
        first = wait_for_check(allowed, photos=1, allow_pause_consent=(mode == "fallback" and not has_gpu))
        return f"裸 CPU 拦截 422 通过；人员={first['person']}，PPE={first['ppe']}"
    finally:
        try:
            http_post(f"{base}/api/cameras/{camera}/stop")
        except OSError:
            pass
        try:
            http_post(config, {"runtime": {"backend": "auto_vulkan", "gpu_id": "auto"}}, method="PUT")
        except OSError:
            pass
        try:
            http_post(f"{base}/api/detect/runtime/retry-gpu")
        except OSError:
            pass


def start_smoke_camera(base: str, cid: int, has_gpu: bool) -> None:
    if has_gpu:
        http_post(f"{base}/api/cameras/{cid}/start")
    else:
        http_post(f"{base}/api/detect/runtime/cpu-consent", {"task_ids": [f"camera:{cid}"], "cap_percent": 50})


def check_file_detection(base: str, pkg: Path, sandbox: Path, timeout: int, has_gpu: bool = True) -> tuple[bool, str]:
    sample = ROOT / "Resources" / "acceptance" / "imgs" / "person-frame.jpg"
    source = sandbox / "photo-input"
    source.mkdir()
    shutil.copyfile(sample, source / "person.jpg")
    _, body = http_post(f"{base}/api/cameras", {
        "name": "发布验收照片", "type": "folder", "source": str(source), "autostart": False,
    })
    folder_id = json.loads(body)["id"]
    start_smoke_camera(base, folder_id, has_gpu)
    finish = time.monotonic() + timeout
    while time.monotonic() < finish:
        _, body = http_get(f"{base}/api/folder-images?camera_id={folder_id}&limit=1")
        items = json.loads(body)["items"]
        if items and items[0]["error"]:
            return False, f"照片读取失败：{items[0]['error']}"
        if items and items[0]["width"]:
            if items[0]["persons"] < 1:
                return False, "已解码的基准照片含有人，随包模型未检出人员"
            break
        _, status_raw = http_get(f"{base}/api/cameras/{folder_id}/status")
        status_info = json.loads(status_raw)
        if status_info.get("status") == "model_error":
            err_detail = status_info.get("last_error") or status_info.get("error") or status_info
            paused = []
            try:
                _, cfg_raw = http_get(f"{base}/api/detect/config", timeout=3)
                paused = ((json.loads(cfg_raw).get("runtime") or {}).get("compute") or {}).get("paused_tasks") or []
            except (OSError, ValueError):
                pass
            return False, f"随包人员模型加载失败：status={err_detail}；paused_tasks={paused}"
        time.sleep(0.5)
    else:
        return False, "有人的基准照片没有完成识别"
    _, body = http_get(f"{base}/api/events?camera_id={folder_id}&category=check")
    checks = json.loads(body)
    if len(checks) != 1 or checks[0]["type"] != "photo_check" or checks[0]["status"] != "recorded":
        return False, "未配置告警规则的正常照片检查没有独立留痕"
    event_url = f"{base}/api/events/{checks[0]['id']}"
    _, image = http_get(f"{event_url}/snapshot")
    if not image.startswith(b"\xff\xd8"):
        return False, "图片检查记录没有可预览的原图"
    _, sample_response = http_post(f"{base}/api/dataset/samples/from-event/{checks[0]['id']}", timeout=20)
    if not json.loads(sample_response).get("sample", {}).get("id"):
        return False, "图片检查记录无法加入标注池"

    with closing(sqlite3.connect(sandbox / "data" / "labsentinel.db")) as db:
        with db:
            db.execute(
                "INSERT INTO app_settings(key,value,updated_ts) VALUES('ppe_model',?,datetime('now'))",
                (str(sandbox / "removed-custom-ppe.onnx"),),
            )
        try:
            _, body = http_get(f"{base}/api/models/ppe/status")
            broken = json.loads(body)
            if broken.get("source") != "custom" or broken.get("installed") is not False or not broken.get("warning"):
                raise ValueError(f"自定义 PPE 缺失后状态应清晰报错而不静默回退随包模型：{broken}")
            broken_folder = sandbox / "broken-ppe-photo"
            broken_folder.mkdir()
            shutil.copyfile(sample, broken_folder / "person.jpg")
            _, body = http_post(f"{base}/api/cameras", {
                "name": "缺失自定义PPE验收", "type": "folder", "source": str(broken_folder), "autostart": False,
            })
            broken_cid = json.loads(body)["id"]
            start_smoke_camera(base, broken_cid, has_gpu)
            broken_deadline = time.monotonic() + timeout
            broken_state = ""
            while time.monotonic() < broken_deadline:
                _, st_body = http_get(f"{base}/api/cameras/{broken_cid}/status")
                broken_state = json.loads(st_body)["status"]
                if broken_state == "model_error":
                    break
                time.sleep(0.25)
            else:
                raise ValueError(f"自定义 PPE 缺失后相机未进入 model_error，实际状态：{broken_state}")
            http_post(f"{base}/api/cameras/{broken_cid}/stop")
        finally:
            with db:
                db.execute("DELETE FROM app_settings WHERE key='ppe_model'")
    _, body = http_get(f"{base}/api/models/ppe/status")
    restored = json.loads(body)
    if restored.get("source") != "bundled" or not restored.get("installed"):
        raise ValueError(f"清除失效自定义 PPE 配置后未能恢复随包 PPE：{restored}")
    check_photo_rules(base, sandbox, sample, timeout, has_gpu)

    ffmpeg = pkg / "tools" / "ffmpeg" / "ffmpeg.exe"
    clip = sandbox / "发布验收视频.mp4"
    subprocess.run(
        [str(ffmpeg), "-hide_banner", "-loglevel", "error", "-nostdin", "-loop", "1",
         "-framerate", "12", "-i", str(sample), "-t", "3", "-vf", "scale=1280:720",
         "-c:v", "libx264", "-pix_fmt", "yuv420p", str(clip)],
        check=True, timeout=20, creationflags=CREATE_NO_WINDOW,
    )
    _, body = http_post(f"{base}/api/cameras", {
        "name": "发布验收视频", "type": "file", "source": str(clip),
    })
    video_id = json.loads(body)["id"]
    _, preview = http_get(f"{base}/api/cameras/{video_id}/snapshot?preview=1", timeout=10)
    if not preview.startswith(b"\xff\xd8") or not preview.endswith(b"\xff\xd9"):
        return False, "启动分析前无法读取视频首帧"
    start_smoke_camera(base, video_id, has_gpu)
    finish = time.monotonic() + timeout
    while time.monotonic() < finish:
        _, body = http_get(f"{base}/api/cameras/{video_id}/status")
        state = json.loads(body)["status"]
        if state == "completed":
            break
        if state in ("error", "model_error"):
            return False, f"无规则视频检查失败，状态 {state}"
        time.sleep(0.5)
    else:
        return False, "无规则视频未完成检查"
    _, body = http_get(f"{base}/api/events?camera_id={video_id}&limit=20")
    events = json.loads(body)
    if len(events) != 1 or events[0]["type"] != "video_check" or events[0]["status"] != "recorded":
        return False, "无规则视频只应有一条检查记录"
    _, image = http_get(f"{base}/api/events/{events[0]['id']}/snapshot")
    if not events[0]["has_snapshot"] or not image.startswith(b"\xff\xd8"):
        return False, "视频检查记录没有可预览的 JPEG 截图"
    if hashlib.sha256(image).hexdigest() != events[0]["snapshot_sha256"]:
        return False, "视频检查截图与记录摘要不符"

    _, body = http_post(f"{base}/api/zones", {
        "camera_id": video_id, "name": "验收区域",
        "polygon": [[0, 0], [1280, 0], [1280, 720], [0, 720]],
    })
    http_post(f"{base}/api/rules", {
        "camera_id": video_id, "zone_id": json.loads(body)["id"], "behavior": "enter",
        "level": 2, "enabled": True,
    })
    start_smoke_camera(base, video_id, has_gpu)
    finish = time.monotonic() + timeout
    state = "未知"
    while time.monotonic() < finish:
        _, body = http_get(f"{base}/api/cameras/{video_id}/status")
        state = json.loads(body)["status"]
        if state == "completed":
            _, body = http_get(f"{base}/api/events?camera_id={video_id}&limit=20")
            events = json.loads(body)
            if not any(event["camera_id"] == video_id and event["type"] == "enter" for event in events):
                return False, "视频已检查完成，但配置的进入规则未生成事件"
            _, body = http_get(f"{base}/api/events?camera_id={video_id}&category=check")
            checks = json.loads(body)
            if len(checks) != 2 or any(event["type"] != "video_check" or event["status"] != "recorded" for event in checks):
                return False, "视频检查结果没有独立留痕"
            _, body = http_get(f"{base}/api/events?camera_id={video_id}&category=alert")
            alerts = json.loads(body)
            if {event["type"] for event in alerts} != {"enter"}:
                return False, "告警分类混入检查结果"
            event_url = f"{base}/api/events/{alerts[0]['id']}"
            _, overlay = http_get(f"{event_url}/overlay")
            overlay = json.loads(overlay)
            if not alerts[0]["has_overlay"] or not overlay.get("box") or not overlay.get("zone"):
                return False, "视频告警没有与截图对应的检测框或区域"
            _, thumb = http_get(f"{event_url}/thumb")
            if not thumb.startswith(b"\xff\xd8"):
                return False, "告警未生成兼容的 JPEG 缩略图"
            http_post(f"{base}/api/cameras/{video_id}/masks", {
                "name": "只用于验收的目标遮罩", "kind": "object_filter",
                "polygon": [[0, 0], [1280, 0], [1280, 720], [0, 720]],
            })
            start_smoke_camera(base, video_id, has_gpu)
            mask_deadline = time.monotonic() + timeout
            while time.monotonic() < mask_deadline:
                _, payload = http_get(f"{base}/api/events?camera_id={video_id}&category=check")
                if len(json.loads(payload)) == 3:
                    break
                time.sleep(0.25)
            else:
                return False, "启用目标过滤遮罩后，视频没有正常完成检查"
            _, payload = http_get(f"{base}/api/events?camera_id={video_id}&category=alert")
            _, audit = http_get(f"{base}/api/review/suppressions?camera_id={video_id}")
            if len(json.loads(payload)) != len(alerts) or not any(
                row["reason"] == "filter_mask" and row["behavior"] == "enter" for row in json.loads(audit)
            ):
                return False, "目标过滤未抑制区域告警，或抑制未留痕"
            check_failed_detection(base, pkg, sandbox, clip, timeout, has_gpu)
            return True, "检查留痕、视频预览、告警截图与叠框、遮罩审计、照片规则和推理失败对照通过"
        if state in ("error", "model_error"):
            return False, f"视频检查失败，状态 {state}"
        time.sleep(0.5)
    return False, f"视频未到达检查完成状态，最后状态 {state}"


def check_photo_rules(base: str, sandbox: Path, sample: Path, timeout: int, has_gpu: bool = True) -> None:
    folder = sandbox / "photo-rule"
    folder.mkdir()
    shutil.copyfile(sample, folder / "person.jpg")
    _, body = http_post(f"{base}/api/cameras", {
        "name": "照片规则验收", "type": "folder", "source": str(folder), "autostart": False,
    })
    cid = json.loads(body)["id"]
    _, body = http_post(f"{base}/api/zones", {
        "camera_id": cid, "name": "画面外区域",
        "polygon": [[5000, 5000], [5100, 5000], [5100, 5100], [5000, 5100]],
    })
    zone = json.loads(body)["id"]
    common = {"camera_id": cid, "behavior": "occupancy_over", "threshold": 0}
    for fields in (
        {"zone_id": zone, "level": 1},
        {"days_of_week": str(datetime.now().isoweekday() % 7 + 1), "level": 1},
        {"enabled": False, "level": 1},
    ):
        http_post(f"{base}/api/rules", {**common, **fields})
    _, body = http_post(f"{base}/api/rules", {**common, "level": 3})
    rule_id = json.loads(body)["id"]
    start_smoke_camera(base, cid, has_gpu)

    def wait_photo(name, expect_alert):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            _, body = http_get(f"{base}/api/folder-images?camera_id={cid}&limit=20")
            for row in json.loads(body)["items"]:
                if row["name"] == name and row["width"] and (row["event_id"] or not expect_alert):
                    if row["error"] or not row["persons"]:
                        raise ValueError(f"照片 {name} 未正确检出人员")
                    return
            time.sleep(0.25)
        raise ValueError(f"照片 {name} 未产生预期检查结果")

    wait_photo("person.jpg", True)
    _, body = http_post(f"{base}/api/rules/{rule_id}", method="DELETE")
    deleted = json.loads(body)["policy_revision"]
    shutil.copyfile(sample, folder / "after-delete.jpg")
    http_post(f"{base}/api/folders/{cid}/scan")
    wait_photo("after-delete.jpg", False)
    _, body = http_post(f"{base}/api/rules", {**common, "level": 2})
    added = json.loads(body)["policy_revision"]
    shutil.copyfile(sample, folder / "after-add.jpg")
    http_post(f"{base}/api/folders/{cid}/scan")
    wait_photo("after-add.jpg", True)
    _, body = http_get(f"{base}/api/cameras/{cid}/status")
    state = json.loads(body)
    if state["status"] != "running" or not deleted < added <= state["applied_policy_revision"]:
        raise ValueError("运行中的照片规则未应用已保存的版本")
    _, body = http_get(f"{base}/api/events?camera_id={cid}&category=alert")
    hits = [(event["type"], event["level"]) for event in json.loads(body)]
    if hits != [("occupancy_over", 2), ("occupancy_over", 3)]:
        raise ValueError(f"照片规则区域、排班、启停、等级或热更新不符：{hits}")


def check_failed_detection(base: str, pkg: Path, sandbox: Path, clip: Path, timeout: int, has_gpu: bool = True) -> None:
    fixture = pkg / "models" / "face_detection_yunet_2023mar.onnx"
    # 这是兼容 RGB 输入的随包人脸模型，输出不符合人员检测器契约。
    with closing(sqlite3.connect(sandbox / "data" / "labsentinel.db")) as db:
        with db:
            db.execute(
                "INSERT INTO app_settings(key,value,updated_ts) VALUES('model.active',?,datetime('now'))",
                (str(fixture),),
            )
        try:
            check_video_failure(base, clip, timeout, "error", r"已处理 0 帧.*[1-9]\d* 帧人员推理失败", has_gpu)
            with db:
                db.execute("UPDATE app_settings SET value=? WHERE key='model.active'", (str(sandbox / "missing-person.onnx"),))
            check_video_failure(base, clip, timeout, "model_error", "人员模型无法加载", has_gpu)
        finally:
            with db:
                db.execute("DELETE FROM app_settings WHERE key='model.active'")


def check_video_failure(base: str, clip: Path, timeout: int, expected: str, detail: str, has_gpu: bool = True) -> None:
    import re

    _, body = http_post(f"{base}/api/cameras", {
        "name": f"视频失败验收-{expected}", "type": "file", "source": str(clip), "autostart": False,
    })
    cid = json.loads(body)["id"]
    start_smoke_camera(base, cid, has_gpu)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        _, body = http_get(f"{base}/api/cameras/{cid}/status")
        state = json.loads(body)["status"]
        if state in ("completed", "model_error", "error"):
            if state != expected:
                raise ValueError(f"视频失败预期状态 {expected}，实际 {state}")
            _, body = http_get(f"{base}/api/events?camera_id={cid}&category=check")
            events = json.loads(body)
            if len(events) != 1 or not re.search(detail, events[0]["detail"]):
                raise ValueError(f"视频未留下 {expected} 对应的检查记录")
            return
        time.sleep(0.25)
    raise ValueError(f"视频未进入 {expected} 终态")


def check_close_mask(base: str, pkg: Path, sandbox: Path, fixture: Path, timeout: int, has_gpu: bool = True) -> None:
    """Use a known unmasked person photo to exercise both source types through the API."""
    source = sandbox / "mask-photo"
    source.mkdir()
    shutil.copyfile(fixture, source / "person.jpg")
    clip = sandbox / "mask-video.mp4"
    subprocess.run([
        str(pkg / "tools/ffmpeg/ffmpeg.exe"), "-hide_banner", "-loglevel", "error",
        "-nostdin", "-loop", "1", "-framerate", "12", "-i", str(fixture), "-t", "4",
        "-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2", "-c:v", "libx264", "-pix_fmt", "yuv420p", str(clip),
    ], check=True, timeout=20, creationflags=CREATE_NO_WINDOW)
    # Isolate the supplement from the bundled detector's own mask votes.
    http_post(f"{base}/api/models/ppe/config", {"violation_conf": .95, "wearing_conf": .95}, method="PUT")
    for enabled in (False, True):
        http_post(f"{base}/api/models/ppe/config", {"close_mask_enabled": enabled}, method="PUT")
        for source_type, path in (("folder", source), ("file", clip)):
            _, body = http_post(f"{base}/api/cameras", {
                "name": f"口罩验收-{source_type}-{enabled}", "type": source_type, "source": str(path),
            })
            camera_id = json.loads(body)["id"]
            http_post(f"{base}/api/rules", {
                "camera_id": camera_id, "zone_id": 0, "behavior": "no_mask", "level": 2, "enabled": True,
            })
            start_smoke_camera(base, camera_id, has_gpu)
            finish = time.monotonic() + timeout
            check_type = "photo_check" if source_type == "folder" else "video_check"
            events = []
            types = set()
            while time.monotonic() < finish:
                _, body = http_get(f"{base}/api/events?camera_id={camera_id}&limit=30")
                events = json.loads(body)
                types = {event["type"] for event in events}
                if check_type in types and (not enabled or "no_mask" in types):
                    break
                time.sleep(0.5)
            if source_type == "folder":
                _, stopped = http_post(f"{base}/api/cameras/bulk", {"ids": [camera_id], "action": "stop"})
                if camera_id not in json.loads(stopped)["ok"]:
                    raise ValueError("口罩验收图片源未停止")
            if check_type not in types or ("no_mask" in types) != enabled:
                raise ValueError(f"{source_type} 启用={enabled} 事件不符：{sorted(types)}")
            if enabled:
                event_id = next(event["id"] for event in events if event["type"] == "no_mask")
                _, image = http_get(f"{base}/api/events/{event_id}/snapshot")
                if not image.startswith(b"\xff\xd8"):
                    raise ValueError(f"{source_type} 未戴口罩告警缺少截图")


def check_lab_rules_and_assistant(base: str, pkg: Path, sandbox: Path, timeout: int, has_gpu: bool = True) -> str:
    fixtures = ROOT / "Resources" / "acceptance" / "imgs"
    source = sandbox / "lab-photos"
    source.mkdir()
    for name in ("lab-day-cctv.jpg", "lab-night-cctv.jpg"):
        shutil.copyfile(fixtures / name, source / name)
    _, body = http_post(f"{base}/api/cameras", {"name": "模拟实验室照片", "type": "folder", "source": str(source)})
    folder = json.loads(body)["id"]
    matrix = {"ppe_policies": [{"zone_id": None, "alternatives": [["coat", "mask"]]}]}
    http_post(f"{base}/api/cameras/{folder}/lab-rules", matrix, method="PUT")
    start_smoke_camera(base, folder, has_gpu)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        _, body = http_get(f"{base}/api/folder-images?camera_id={folder}&limit=5")
        photos = json.loads(body)["items"]
        if any(row["error"] for row in photos):
            raise ValueError("合成监控照片处理失败")
        if len(photos) == 2 and all(row["width"] for row in photos):
            break
        time.sleep(0.2)
    else:
        raise ValueError("合成监控照片未完成处理")
    if not all(row["persons"] > 0 for row in photos):
        raise ValueError("随包人员模型未在白天或夜视基准图检出目标")
    http_post(f"{base}/api/cameras/bulk", {"ids": [folder], "action": "stop"})

    video = sandbox / "高位广角参考线.mp4"
    subprocess.run(
        [str(pkg / "tools" / "ffmpeg" / "ffmpeg.exe"), "-hide_banner", "-loglevel", "error", "-nostdin",
         "-loop", "1", "-framerate", "10", "-i", str(fixtures / "lab-day-cctv.jpg"), "-t", "4",
         "-c:v", "libx264", "-pix_fmt", "yuv420p", str(video)],
        check=True, timeout=20, creationflags=CREATE_NO_WINDOW,
    )
    _, body = http_post(f"{base}/api/cameras", {"name": "参考线验收视频", "type": "file", "source": str(video)})
    camera = json.loads(body)["id"]
    line = {"name": "测试参考线", "kind": "hood_lean", "zone_id": None, "points": [[0.40, 0.70], [0.18, 0.70]]}
    http_post(f"{base}/api/cameras/{camera}/lab-rules", {"reference_lines": [line]}, method="PUT")
    start_smoke_camera(base, camera, has_gpu)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        _, body = http_get(f"{base}/api/cameras/{camera}/status")
        state = json.loads(body)["status"]
        if state == "completed":
            break
        if state in {"error", "model_error"}:
            raise ValueError(f"参考线验收视频状态为 {state}")
        time.sleep(0.2)
    else:
        raise ValueError("参考线验收视频未完成处理")
    _, body = http_get(f"{base}/api/events?camera_id={camera}&limit=20")
    events = json.loads(body)
    if not any(event["type"] == "video_check" for event in events):
        raise ValueError("参考线验收视频没有独立检查记载")
    alarm = next((event for event in events if event["type"] == "hood_lean"), None)
    if not alarm or alarm["error_code"] != "HOOD_LEAN" or not alarm["has_snapshot"]:
        raise ValueError("视频未产生带证据的参考线告警")

    _, body = http_post(f"{base}/api/assistant/sessions", {"title": "参考线记载验收", "scope": {"camera_id": camera}})
    session = json.loads(body)["id"]
    _, body = http_post(f"{base}/api/assistant/sessions/{session}/messages", {
        "request_id": "smoke-session-turn", "revision": 0, "question": f"复核事件 #{alarm['id']}",
    })
    message = json.loads(body)
    if message.get("model") or message["evidence_mode"] != "record_only" or message["facts"]["event"]["id"] != alarm["id"]:
        raise ValueError("未配置 API 时问答没有降级为对应事件记录")
    _, body = http_post(f"{base}/api/assistant/reports", {
        "request_id": "smoke-offline-report", "period": "day", "scope": {"camera_id": camera},
    })
    report = json.loads(body)
    if report["facts"]["counts"]["alerts"] < 1 or report.get("model"):
        raise ValueError("本地日报缺少参考线告警统计")
    _, report_text = http_get(f"{base}/api/assistant/reports/{report['id']}/export.md")
    if b"LabSentinel" not in report_text:
        raise ValueError("Markdown 报告无法导出")
    photo_results = ", ".join(
        f"{row['name']} 人员={row['persons']} 实验服穿戴={row['ppe_wearing']} 确认未穿={row['ppe_no']}"
        for row in photos
    )
    return f"{photo_results}，参考线事件、截图、本地问答与报告导出正常"


def main() -> int:
    ap = argparse.ArgumentParser(description="Rust 单二进制便携包冒烟（RA3/UX3）")
    source = ap.add_mutually_exclusive_group(required=True)
    source.add_argument("--zip", type=Path)
    source.add_argument("--install-dir", type=Path)
    ap.add_argument("--timeout", type=int, default=90)
    ap.add_argument("--mask-fixture", type=Path, help="可选，已知未戴口罩的单人近景照片，用于独立验证口罩补判")
    ap.add_argument("--vulkan-validation", choices=("active", "luid", "uuid", "fallback"),
                    help="验证灰度包 Vulkan 自动选卡、物理显卡选择或无效设备回退。uuid 要求设备 UUID")
    ap.add_argument("--keep", action="store_true")
    a = ap.parse_args()
    if a.zip is not None and not a.zip.is_file():
        print(f"[FAIL] zip 不存在: {a.zip}")
        return 1
    if a.install_dir is not None and not a.install_dir.is_dir():
        print(f"[FAIL] 安装目录不存在: {a.install_dir}")
        return 1
    tmp = Path(tempfile.mkdtemp(prefix="ls-rust-smoke-"))
    ok_all = True
    proc = None
    try:
        # [1] 隔离解包
        if a.zip is not None:
            pkg = tmp / "pkg"
            with __import__("zipfile").ZipFile(a.zip) as z:
                z.extractall(pkg)
        else:
            pkg = a.install_dir.resolve()
        exe = pkg / "labsentinel-server.exe"
        if not exe.is_file():
            exe = pkg / "labsentinel-server"
        required = [exe, pkg / "tools" / "go2rtc.exe", pkg / "tools" / "go2rtc-LICENSE.txt"]
        required.extend((pkg / "LICENSE", pkg / "models" / "close-mask-LICENSE.txt"))
        missing = [p.relative_to(pkg).as_posix() for p in required if not p.is_file()]
        missing.extend(f"models/{name} 缺失或校验失败" for name in PORTABLE_MODEL_ASSETS
                       if not valid_model_asset(pkg / "models" / name))
        ok1 = not missing
        print(f"[{'PASS' if ok1 else 'FAIL'}] 1 产物文件 —— {', '.join(missing) if missing else '服务、流媒体网关及近景口罩模型齐备'}")
        ok_all &= ok1
        if not ok1:
            return 1

        # [2] 隔离环境启动（数据/DB 全在 sandbox，不污染真实 LOCALAPPDATA）
        sandbox = tmp / "sandbox"
        (sandbox / "data").mkdir(parents=True)
        port = 18180
        env = {key: value for key, value in os.environ.items()
               if not key.upper().startswith(("LS_", "ORT_"))}
        env.update({
            "LS_DB_PATH": str(sandbox / "data" / "labsentinel.db"),
            "LS_DATA_DIR": str(sandbox / "data"),
            "LS_PORT": str(port),
            "LS_HOST": "127.0.0.1",
            "LS_WEB_DIST": str(pkg / "web"),
            "LS_ADMIN_TOKEN": "",
            "LS_LAUNCHER_NO_BROWSER": "1",
        })
        proc = subprocess.Popen(
            [str(exe)], cwd=str(pkg), env=env,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            creationflags=CREATE_NO_WINDOW)
        base = f"http://127.0.0.1:{port}"

        # [3] 就绪轮询（/api/health/ready）
        ok3, last = False, ""
        deadline = time.time() + a.timeout
        while time.time() < deadline:
            if proc.poll() is not None:
                last = f"进程提前退出 rc={proc.returncode}"
                break
            try:
                st, body = http_get(f"{base}/api/health/ready", timeout=1.0)
                if st == 200 and json.loads(body).get("status") == "ready":
                    ok3 = True
                    break
            except (OSError, ValueError) as e:
                last = f"{type(e).__name__}"
            time.sleep(1)
        readiness = "ready" if ok3 else (last or "timeout")
        print(f"[{'PASS' if ok3 else 'FAIL'}] 3 就绪 —— {readiness}")
        ok_all &= ok3

        # [4] /api/system：backend=rust + version 精确匹配包内 VERSION + PPE 状态可达
        ok4, detail = False, ""
        want_ver = (pkg / "VERSION").read_text("ascii").strip() if (pkg / "VERSION").is_file() else ""
        try:
            st, body = http_get(f"{base}/api/system", timeout=3)
            j = json.loads(body)
            got_ver = j.get("version") or ""
            ver_ok = (got_ver == want_ver) if want_ver else bool(got_ver)
            st_ppe, body_ppe = http_get(f"{base}/api/models/ppe/status", timeout=3)
            j_ppe = json.loads(body_ppe) if st_ppe == 200 else {}
            ppe_ok = (st_ppe == 200 and isinstance(j_ppe.get("enabled"), bool)
                      and j_ppe.get("coat_confirmation") is True
                      and j_ppe.get("close_mask_available") is True
                      and j_ppe.get("close_mask_enabled") is False)
            if ppe_ok:
                for enabled in (True, False):
                    _, changed = http_post(f"{base}/api/models/ppe/config", {"close_mask_enabled": enabled}, method="PUT")
                    _, status = http_get(f"{base}/api/models/ppe/status")
                    ppe_ok &= (json.loads(changed).get("close_mask_enabled") is enabled
                               and json.loads(status).get("close_mask_enabled") is enabled)
            _, body_runtime = http_get(f"{base}/api/detect/config", timeout=8)
            runtime = json.loads(body_runtime).get("runtime", {})
            adapters = runtime.get("adapters")
            expected_vulkan = (pkg / "vulkan" / "ncnn.dll.xz").is_file()
            runtime_ok = (runtime.get("ep") in {"cpu", "dml", "vulkan", "gpu_paused", "none"}
                          and isinstance(adapters, list)
                          and isinstance(runtime.get("compute"), dict)
                          and runtime.get("vulkan_available", False) is expected_vulkan)
            vulkan_count = sum(adapter.get("vulkan_index") is not None for adapter in adapters or [])
            ok4 = st == 200 and j.get("backend") == "rust" and ver_ok and ppe_ok and runtime_ok
            detail = (f"backend={j.get('backend')} version={got_ver} (want={want_ver}) "
                      f"ppe_enabled={j_ppe.get('enabled')} GPU={len(adapters or [])} Vulkan={vulkan_count} "
                      f"灰度能力={runtime.get('vulkan_available', False)}")
        except (OSError, ValueError) as e:
            detail = repr(e)
        print(f"[{'PASS' if ok4 else 'FAIL'}] 4 /api/system + PPE —— {detail}")
        ok_all &= ok4

        # [5] 前端 SPA（index + immutable 资产头抽验）
        ok5, detail5 = False, ""
        try:
            st, html = http_get(f"{base}/", timeout=3)
            marker = b'id="app"' in html
            asset_ok = True
            import re as _re
            assets = _re.findall(r'(?:src|href)="(/assets/[^"]+)"', html.decode("utf-8", "replace"))
            if assets:
                st2, _ = http_get(f"{base}{assets[0]}", timeout=3)
                asset_ok = st2 == 200
            ok5 = st == 200 and marker and asset_ok
            detail5 = f"根标记={'命中' if marker else '缺失'} 资产 {assets[0] if assets else '无'}"
        except (OSError, ValueError) as e:
            detail5 = repr(e)
        print(f"[{'PASS' if ok5 else 'FAIL'}] 5 前端 —— {detail5}")
        ok_all &= ok5

        if ok3 and a.vulkan_validation:
            try:
                detail = check_vulkan_runtime(base, sandbox, a.timeout, a.vulkan_validation)
                print(f"[PASS] Vulkan 灰度 {a.vulkan_validation} —— {detail}")
            except (OSError, ValueError, KeyError) as error:
                print(f"[FAIL] Vulkan 灰度 {a.vulkan_validation} —— {format_error(error)}")
                ok_all = False

        # 遵照 LS-000：默认走真实 GPU 路径；仅在无物理 GPU 的无头 CI 上通过受限 CPU 知情同意接口
        # 放行全部检测阶段（含照片/视频检测、实验室规则/助手、近景口罩对照），全部结束后统一撤回。
        has_gpu = True
        consent_stop = __import__("threading").Event()
        consent_thread = None
        if ok3:
            try:
                _, cfg_body = http_get(f"{base}/api/detect/config", timeout=8)
                has_gpu = bool(((json.loads(cfg_body).get("runtime") or {}).get("compute") or {}).get("gpu_available"))
            except (OSError, ValueError):
                has_gpu = False
            if not has_gpu:
                def _consent_paused_tasks() -> None:
                    while not consent_stop.is_set():
                        try:
                            _, b = http_get(f"{base}/api/detect/config", timeout=3)
                            paused = [
                                t["task_id"]
                                for t in (((json.loads(b).get("runtime") or {}).get("compute") or {}).get("paused_tasks") or [])
                                if t.get("task_id")
                            ]
                            if paused:
                                http_post(f"{base}/api/detect/runtime/cpu-consent", {"task_ids": paused, "cap_percent": 50})
                        except (OSError, ValueError):
                            pass
                        consent_stop.wait(0.5)
                consent_thread = __import__("threading").Thread(target=_consent_paused_tasks, daemon=True)
                consent_thread.start()

        try:
            try:
                if ok3:
                    detection_ok, detection_detail = check_file_detection(base, pkg, sandbox, a.timeout, has_gpu=has_gpu)
                else:
                    detection_ok, detection_detail = False, "服务未就绪"
            except (OSError, ValueError, KeyError, subprocess.SubprocessError, sqlite3.Error) as error:
                detection_ok, detection_detail = False, format_error(error)
            print(f"[{'PASS' if detection_ok else 'FAIL'}] 6 随包照片与视频检测 —— {detection_detail}")
            ok_all &= detection_ok

            # Keep the new acceptance checks as a gate for every later package too.
            release_core = want_ver.split("+", 1)[0].split("-", 1)[0].split(".")
            has_lab_rules = all(part.isascii() and part.isdecimal() for part in release_core) and tuple(map(int, release_core)) >= (0, 7, 5)
            if detection_ok and has_lab_rules:
                try:
                    detail = check_lab_rules_and_assistant(base, pkg, sandbox, a.timeout, has_gpu=has_gpu)
                    print(f"[PASS] 0.7.5 实验室规则与安全助手 —— {detail}")
                except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
                    print(f"[FAIL] 0.7.5 实验室规则与安全助手 —— {format_error(error)}")
                    ok_all = False

            if detection_ok and a.mask_fixture is not None:
                try:
                    check_close_mask(base, pkg, sandbox, a.mask_fixture.resolve(strict=True), a.timeout, has_gpu=has_gpu)
                    print("[PASS] 近景口罩对照 —— 启用后，照片与视频均生成带截图的未戴口罩告警")
                except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
                    print(f"[FAIL] 近景口罩对照 —— {format_error(error)}")
                    ok_all = False
        finally:
            consent_stop.set()
            if consent_thread is not None:
                consent_thread.join(timeout=3)
            if ok3 and not has_gpu:
                try:
                    http_post(f"{base}/api/detect/runtime/retry-gpu")
                except OSError:
                    pass

        # [6] UX3 GUI 形态：无控制台子系统的 exe 照常就绪（步骤 3 即证——release
        # 二进制 windows_subsystem="windows"；此处断言进程仍存活且 API 可响应），
        # 加 shutdown API 优雅退出（托盘「退出」同一函数；0.5s 内进程消失）
        ok6, detail6 = False, ""
        try:
            st, _ = http_get(f"{base}/api/health/live", timeout=2)
            alive = proc.poll() is None
            if st == 200 and alive:
                st2, body2 = http_post(f"{base}/api/system/shutdown", timeout=3)
                exited = False
                for _ in range(10):
                    if proc.poll() is not None:
                        exited = True
                        break
                    time.sleep(0.5)
                rc = proc.returncode
                ok6 = exited and rc == 0
                detail6 = f"shutdown={st2} 进程退出={'是' if exited else '否'} rc={rc}"
            else:
                detail6 = f"live={st} alive={alive}"
        except (OSError, ValueError) as e:
            detail6 = repr(e)
        print(f"[{'PASS' if ok6 else 'FAIL'}] 7 GUI 形态 + shutdown 优雅退出 —— {detail6}")
        ok_all &= ok6
    finally:
        if proc is not None and proc.poll() is None:
            subprocess.run(["taskkill", "/PID", str(proc.pid), "/T", "/F"],
                           capture_output=True, creationflags=CREATE_NO_WINDOW)
        if not ok_all:
            logs_dir = tmp / "sandbox" / "data" / "logs"
            crash_log = logs_dir / "crash.log"
            if crash_log.is_file():
                try:
                    print("[诊断] crash.log:")
                    print(crash_log.read_text(encoding="utf-8", errors="replace").strip())
                except OSError:
                    pass
            server_logs = sorted(logs_dir.glob("server-*.log"), key=lambda p: p.stat().st_mtime, reverse=True) if logs_dir.is_dir() else []
            if server_logs:
                try:
                    tail = server_logs[0].read_text(encoding="utf-8", errors="replace").splitlines()[-30:]
                    print(f"[诊断] {server_logs[0].name} 末尾 {len(tail)} 行:")
                    for line in tail:
                        print("  " + line)
                except OSError:
                    pass
        if a.keep:
            print(f"[保留] 现场: {tmp}（--keep）")
        else:
            try:
                shutil.rmtree(tmp)
                print("[清理] 已删除 " + str(tmp))
            except OSError as error:
                print(f"[FAIL] 无法清理测试目录 {tmp}: {error}")
                ok_all = False
    print(f"[结果] {'PASS' if ok_all else 'FAIL'}")
    return 0 if ok_all else 1


if __name__ == "__main__":
    sys.exit(main())
