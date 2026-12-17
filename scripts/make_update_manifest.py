"""T-408 / LS-011：生成签名更新清单 latest.json（供 GET /api/update/check 消费）。

产物：
  {version, published_at, channel, min_app_version, notes_url, notes?, mirrors?,
   platforms: {"windows-x64": {...}, "windows-x64-setup": {...}}}
  以及 latest.json.minisig（标准 4 行 minisign 格式；服务端支持 Ed 纯 Ed25519 与
  ED Blake2b-512 预哈希 + trusted comment 全局签名校验，公钥由 LS_UPDATE_PUBKEY 配置）
用法:
  python scripts/make_update_manifest.py --base-url https://github.com/windyxyz/LabSentinel/releases/download/v1.0.0
  python scripts/make_update_manifest.py --base-url https://... --mirror https://mirror.example/latest.json --sign-key D:/keys/minisign.key
"""
import argparse
import base64
import hashlib
import json
import shutil
import subprocess
import sys
import urllib.parse
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DIST = ROOT / "Resources" / "dist"


def _sha256(p: Path) -> str:
    h = hashlib.sha256()
    with p.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def _validate_https_url(url: str, label: str) -> str:
    parsed = urllib.parse.urlsplit(url.strip())
    if parsed.scheme != "https" or not parsed.hostname:
        raise SystemExit(f"[失败] {label} 必须为有效 https URL: {url}")
    if parsed.username or parsed.password or parsed.query or parsed.fragment:
        raise SystemExit(f"[失败] {label} 不允许携带凭据、查询串或片段: {url}")
    return url.strip().rstrip("/")


def find_artifact(pattern: str) -> Path | None:
    hits = sorted(DIST.glob(pattern), key=lambda p: p.stat().st_mtime, reverse=True)
    return hits[0] if hits else None


def build(
    base_url: str,
    channel: str,
    mirrors: list[str] | None = None,
    notes: str = "",
) -> dict:
    ver = (ROOT / "VERSION").read_text("ascii").strip()
    platforms: dict[str, dict] = {}
    rust_zip = find_artifact("labsentinel-rust-*.zip")
    if rust_zip:
        platforms["windows-x64"] = {
            "url": f"{base_url}/{rust_zip.name}", "sha256": _sha256(rust_zip),
            "size": rust_zip.stat().st_size, "kind": "single-binary"}
    setup_exe = find_artifact("LabSentinel-setup-*.exe")
    if setup_exe:
        platforms["windows-x64-setup"] = {
            "url": f"{base_url}/{setup_exe.name}", "sha256": _sha256(setup_exe),
            "size": setup_exe.stat().st_size, "kind": "installer"}
    if not platforms:
        raise SystemExit("[失败] Resources/dist 下没有可发布的 Rust ZIP 或 setup.exe（先构建）")
    manifest: dict = {
        "version": ver,
        "published_at": datetime.now().isoformat(timespec="seconds"),
        "channel": channel,
        "min_app_version": ver,
        "notes_url": f"{base_url}/CHANGELOG.md",
        "platforms": platforms,
    }
    if notes.strip():
        manifest["notes"] = notes.strip()
    clean_mirrors = [_validate_https_url(m, "mirror") for m in (mirrors or []) if m.strip()]
    if clean_mirrors:
        manifest["mirrors"] = clean_mirrors
    return manifest


def validate_minisig_format(sig_path: Path) -> str:
    """校验标准 4 行 minisign 签名文件结构（Ed / ED + trusted comment + 全局签名）。"""
    lines = sig_path.read_text(encoding="utf-8").splitlines()
    if len(lines) != 4:
        raise ValueError(f"minisig 须为标准 4 行格式，实得 {len(lines)} 行")
    if not lines[0].startswith("untrusted comment:"):
        raise ValueError("minisig 第 1 行缺少 untrusted comment:")
    sig_raw = base64.b64decode(lines[1], validate=True)
    if len(sig_raw) != 74 or sig_raw[:2] not in (b"Ed", b"ED"):
        raise ValueError("minisig 第 2 行签名算法/长度非法（仅支持 Ed 或 ED + 8B key_id + 64B Ed25519）")
    if not lines[2].startswith("trusted comment:"):
        raise ValueError("minisig 第 3 行缺少 trusted comment:")
    global_sig = base64.b64decode(lines[3], validate=True)
    if len(global_sig) != 64:
        raise ValueError("minisig 第 4 行全局签名长度必须为 64 字节")
    return sig_raw[:2].decode("ascii")


def sign(path: Path, key: str | None, pubkey: str | None = None, trusted_comment: str = "") -> None:
    exe = shutil.which("minisign") or (key and str(Path(key).with_name("minisign.exe")))
    if not exe or not key:
        print("[提示] 未提供 minisign（--sign-key + PATH 中的 minisign）——清单未签名")
        print("       部署 minisign 后重跑；服务端配置 LS_UPDATE_PUBKEY 时强制校验 .minisig（LS-011）")
        return
    cmd = [exe, "-S", "-s", key, "-m", str(path)]
    if trusted_comment.strip():
        cmd += ["-t", trusted_comment.strip()]
    r = subprocess.run(cmd, capture_output=True, text=True, errors="replace")
    if r.returncode != 0:
        raise SystemExit(f"[失败] minisign 签名失败: {r.stderr[:200]}")
    sig_path = Path(f"{path}.minisig")
    alg = validate_minisig_format(sig_path)
    print(f"[签名] {sig_path}（格式校验通过，alg={alg}）")
    if pubkey:
        vr = subprocess.run([exe, "-V", "-P", pubkey.strip(), "-m", str(path), "-x", str(sig_path)],
                            capture_output=True, text=True, errors="replace")
        if vr.returncode != 0:
            raise SystemExit(f"[失败] minisign 公钥自验失败: {vr.stderr[:200]}")
        print("[验签] minisign 公钥自验通过")


def main() -> int:
    ap = argparse.ArgumentParser(description="生成更新清单 latest.json（LS-011）")
    ap.add_argument("--base-url", required=True, help="发布资产基地址（https，不含查询串/凭据）")
    ap.add_argument("--channel", default="stable")
    ap.add_argument("--mirror", action="append", default=[],
                    help="可选镜像清单 URL（https，可重复指定，按顺序作为国内回退源写入 mirrors）")
    ap.add_argument("--notes", default="", help="可选发布摘要文本")
    ap.add_argument("--out", default=str(DIST / "latest.json"))
    ap.add_argument("--sign-key", default="", help="minisign 私钥路径（可选）")
    ap.add_argument("--pubkey", default="", help="可选 minisign 公钥（签名后自动调用 minisign -V 自验）")
    ap.add_argument("--trusted-comment", default="", help="可选 minisign trusted comment")
    a = ap.parse_args()
    base_url = _validate_https_url(a.base_url, "base-url")
    data = build(base_url, a.channel, mirrors=a.mirror, notes=a.notes)
    out = Path(a.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"[OK] {out}")
    print(json.dumps(data, ensure_ascii=False, indent=2))
    sign(out, a.sign_key or None, pubkey=a.pubkey or None, trusted_comment=a.trusted_comment)
    return 0


if __name__ == "__main__":
    sys.exit(main())
