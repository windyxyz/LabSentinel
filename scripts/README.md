# scripts/ · 构建 / 验收 / 运维脚本

> RA4.2（ADR-0011）：Python 运行时（原 `server/`）与 Python 便携打包链已退役。
> 本目录的 Python 脚本只服务**构建、验收与开发**，不是产品运行时依赖。
> 最终用户只需要发布包里的 `LabSentinel.bat`。

## 发布 / 构建

| 脚本 | 用途 |
|---|---|
| `prepare_rust_assets.py` | 校验全部 8 个随仓正式随包模型（人员/PPE/复核/姿态/口罩，缺失时按锁补齐）并准备 ffmpeg/ffprobe、锁定 ORT/DirectML DLL（排除 `DirectML.Debug.dll` 等未锁定 DLL）、go2rtc（哈希锁校验） |
| `build_rust.py` | 构建 Rust 单二进制统一 staging（Windows x64 默认带锁定 ORT-DirectML + 锁定 Vulkan/ncnn，二次校验禁止未锁定/调试 DLL 入包）；`--strict` 资产齐全才出包，`--zip` 打 zip |
| `build_setup_exe.py` | 调用 Inno Setup 7（ISCC.exe）将同一 staging 编译为 `LabSentinel-setup-<版本>.exe` |
| `vulkan_assets.py` | 按 `assets.lock.json` 校验锁定 `scripts/assets/ncnn-windows-x64.zip` 及解压后 `ncnn.dll` |
| `sign_windows_release.ps1` | 签名并验证 Windows 主程序，组装 ZIP 和安装器，验证安装器签名后生成 LF 格式 SHA-256 清单 |
| `smoke_rust.py` | 发行包/安装目录隔离冒烟（解包 → 启动 → 就绪 → API/前端/检测/LS-000/规则与助手 → 停止） |
| `fetch_assets.py` | 按 `assets.lock.json` 下载并 SHA256 校验外部资产 |
| `bump_version.py` | 版本号单源同步（`VERSION` → `web/package.json`、`engine-rs/Cargo.toml`、`deploy/windows/installer.iss`、`docs/openapi.json`） |
| `contract_audit.py` | 前端-后端路由契约静态审计 + `installer.iss` UTF-8 BOM 门禁 |
| `rust_route_coverage.py` | 核对运行程序与 OpenAPI 的路由登记（`--exe`/`--strict`） |
| `make_update_manifest.py` | 生成更新清单 `latest.json`（`windows-x64`/`windows-x64-setup`、可选 `--mirror` 国内镜像回退列表、`--notes` 及标准 4 行 `Ed`/`ED` `.minisig` 伴生签名与结构自检） |

在 GitHub Actions 手动运行 `release` 可以在干净的 Windows 运行器验证个人安装、原生服务和卸载。Windows x64 构建默认从单一 staging（`Resources/dist/rust/labsentinel-server`）组装包含 ORT-DirectML 与 `scripts/assets/ncnn-windows-x64.zip` 锁定 Vulkan 运行时的双产物（`labsentinel-rust-*.zip` 与 `LabSentinel-setup-*.exe`），产物上传至 `labsentinel-windows-acceptance`。ORT/DirectML 运行时锁位于 `assets.lock.json` 的 `ort_runtime` 段（默认仅随包锁定 `onnxruntime.dll`，沿用 Win10 1709+ 系统 `DirectML.dll`；若后续评估后填入 `directml_dll` 锁条目即同锁校验入包，始终强制排除 `DirectML.Debug.dll` 与未锁定 DLL）。资产哈希见 `assets.lock.json`，许可见 `NOTICE`。

发布标签走 `release-signing` 环境。将该环境限制为经过审阅的发布标签，并配置审批。专用 Windows x64 签名运行器使用 `labsentinel-signing` 标签，需要 PowerShell 7、Python、Inno Setup 7 和 Windows SDK 的 SignTool。签名账户需能访问当前用户证书库中的代码签名证书及其私钥。在 `release-signing` 的 Variables 中将证书指纹设为 `LS_SIGNING_THUMBPRINT`。校验双产物及签名后才会创建 Release 草稿。

## 验收 / 测试

| 脚本 | 用途 |
|---|---|
| `acceptance_vlm.py` | 外部联网模型（VLM）通路验收：mock 端点 + 真实素材，openai_compat 帧协议/回填/事件全链 |
| `mock_vlm_server.py` | 上述验收的 OpenAI 兼容 mock 模型端（确定性启发式判定） |
| `sample_benchmark.ps1` | 压测采样脚本：采集主进程与子进程树 CPU、GPU 引擎占用与内存指标 |

## 运维 / 开发

| 脚本 | 用途 |
|---|---|
| `start-all.bat` / `stop-all.bat` | 源码开发启停（Rust API 8000 / 托管 go2rtc / Vite 5173） |

## 说明

- 退役清单（保留在 git 历史中）：`build_portable.py`、`install_portable.py`、`installer.py`、
  `portable_launcher.py`、`smoke_portable.py`、`deploy.py`、`doctor.py`、`health_check.py`、
  `backup_data.py`、`seed_demo.py`、`export_openapi.py`、`release_manifest.py`、
  `release_check.py`、`rc_regression.py`、`probe_runtime.py`、`secrets_rekey.py`、
  `verify_sidecar_evidence.py`、`opentip_hashes.py`、`make_sbom.py`、`soak_mixed_gray.py`、
  `build_launcher_exe.py`、`acceptance_rust_only.py`、`清理重复验收缓存.ps1` 及 `server/` Python 服务端。
- 备份/恢复/诊断/模型下载等人机功能现在都由 Rust 控制面提供（网页「设置」「模型管理」）。
- `.bat` 按 **GBK/ANSI** 保存（cmd OEM 代码页）；Python 脚本 UTF-8。
