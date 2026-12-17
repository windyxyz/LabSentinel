# LabSentinel · 当前进度

## Latest Handoff Snapshot

**2026-12-17 · `LS-010`、`LS-011`、`LS-012` 全部实施、定向验证通过并移出任务表；完成 `.gitignore` 全面防污染加固与 8 个正式随包模型随仓放行。**
- **`LS-010`（通知推送增强）**：`ls-dispatch` + `ls-jobs` + `ls-server/handlers/alerts.rs` + `web/` 补齐钉钉/飞书可选 HMAC-SHA256 加签与 Markdown/交互卡片（飞书拒收文本回退）、通用 Webhook 自定义 `body_template`（单遍渲染 + JSON 转义 + `X-LS-Signature`）、Email 附带 JPEG q82 截图（`MultiPart`）、轻量 `Channel::Bark`（强制 HTTPS + 防 SSRF，零新 crate）及 8 个 HTTP 渠道可选 `proxy_url`（`ureq` 内置 `socks-proxy`）；`secret`/`device_key`/`proxy_url` 全走 Fernet 加密存库与脱敏回显。
- **`LS-011`（排障诊断包、崩溃落盘与更新镜像/验签闭环）**：`logger.rs` 新增 512 KiB 滚动脱敏 `crash.log` 与 panic hook；`/api/diagnostics/bundle.zip` 去除硬编码 `providers`，纳入真实 GPU 枚举、角色级设备、`ComputeRuntime` 暂停/CPU 限额快照、硬件验证指纹、慢推理健康态、最近 50 条脱敏失败投递与尾部 `crash.log`；`minisig.rs` + `update_check_status` + `scripts/make_update_manifest.py` 实现国内镜像源顺序回退（403/429/5xx/超时切换）与标准 4 行 `Ed`/`ED`（纯 Ed25519 + 纯安全 Rust RFC 7693 Blake2b-512 + `trusted comment`）真实验签；前端新增 `DiagnosticsPanel.vue` 并在 `DetectPanel`/`Cameras`/`AlertSettings`/`AlertOperations` 补齐一键排障入口。
- **`LS-012`（DirectML 长期底座加固、硬件验证指纹缓存与推理可观测性）**：`ls-infer::ort_session` + `storage.rs` + `main.rs` 落地受管 `ort-graph-cache` 优化图缓存（按内容 SHA-256 + 版本 + EP + 适配器生成键，纳入 `storage.rs` 分组/软水位清理与版本升级自动清空，A1 单线程串行保护 100% 不动）；`gpu_enum.rs` + `detect.rs` + `worker.rs` 持久化硬件验证指纹与 `validated_engines`/`last_failed_engine`；`performance.rs` + `DetectPanel.vue` 落地持续慢推理显式健康告警（绝不静默降级 CPU）；`tools/export_onnx.py` 与 `export_labcoat_confirm.py` 接入 `onnxslim` 计算图精简；`assets.lock.json`（`ort_runtime`）+ `prepare_rust_assets.py` + `build_rust.py` 强制阻断 `DirectML.Debug.dll` 等未锁定 DLL 并预留独立 `DirectML.dll` 哈希锁校验入口。
- **`.gitignore` 防污染与 8 个随包模型随仓**：全面屏蔽 50/50 凭据/密钥/证书/运行日志/崩溃转储/诊断包/本地库/备份/槽位/缓存路径（437 个已跟踪正本 `0` 误伤）；白名单放行 `PORTABLE_MODEL_ASSETS` 全部 8 个正式随包资产（同步更新 `models/README.md`、`docs/guide/部署指南.md`、`NOTICE`、`scripts/README.md`），14 项训练/实验/量化/槽位残件严格拦截。
- **本轮真实定向验证与缓存清理**：
  - **Rust（`stable-x86_64-pc-windows-msvc`，`--offline`，0 新增外部 crate，`engine-rs/Cargo.lock` 已同步）**：`cargo fmt --all -- --check` **PASS（0 差异）**；`cargo clippy --offline -p ls-dispatch -p ls-jobs -p ls-infer -p ls-server --all-targets --all-features -- -D warnings` **PASS（0 警告）**；**20/20 新增定向单测全部通过**（`ls-dispatch` 5 单元 + 2 集成、`ls-infer` 3、`ls-server` 10）。临时 `C:\Users\User\AppData\Local\Temp\ls-target-verify` 已彻底删除且 `engine-rs/target` 不存在。
  - **前端（`web/`）**：`npx vitest run` **25/25 文件、133/133 用例全绿**（含新增 `ls010_012.test.js` 7 条，耗时 7.54s）；`npm run build` **PASS**（457ms）。
  - **脚本、契约与文档**：5 个改动 `.py` `py_compile` 与 `--help` 均 `rc=0`；`python -B -X utf8 scripts/contract_audit.py` **PASS**；`assets.lock.json` / `docs/openapi.json` JSON 校验通过；全仓 Markdown 相对链接 `0` 断链；`.ruff_cache`、`scripts/__pycache__`、`tools/__pycache__`、`engine-rs/target`、`ls-target-verify` 全部清零。
- **未执行项（按用户红线）**：未改 `VERSION`（保持 `0.9.6`），未运行全量测试、双包实构建、全链路冒烟或哈希校验，未执行 `git commit`/`push`/`tag`。

**2026-12-17 · 范围变更（`relay-scope-change`）：将 BetterGI/March7thAssistant 高价值工程实践与 DirectML 长期通用底座加固正式编入路线图与任务表（新增 `LS-010`～`LS-012`，均标 `READY`，不设 `ACTIVE`）。**
- 新增任务：`LS-010`（通知推送增强：钉钉/飞书加签、通用 Webhook 模板、Email 带图、Bark 与可选代理）、`LS-011`（排障诊断包升级、panic 崩溃落盘 `crash.log`、故障横幅一键排障、更新源镜像回退与 `minisig` 真实验签）、`LS-012`（明确 ORT-DirectML 跨厂商长期通用底座定位 + 硬件验证指纹缓存 + 受管 ORT 图缓存 + 精简 `DirectML.dll` 评估 + `onnxslim` 与慢推理显式健康告警）。
- 本次仅同步文档（`v1.0.0-roadmap.md` 与 `docs/maintenance/` 六件套），未改任何代码或 `VERSION`，未跑构建/测试/哈希，未做 git 写操作；下一可选切入点为 `LS-010` / `LS-011` / `LS-012`（待用户明确开工指令后再锁定单一 `ACTIVE`）。

**2026-12-17 · 完成全仓四路接手审阅（核心引擎 / `ls-server` / 前端 / 工程化与文档）问题全量修复、定向验证、构建缓存清理与外部参考调研。**
- **Rust 核心 8 crate（14 文件）**：修补 LS-001 PPE ROI 精检与 `coat_confirmation` 吞错、升级告警模板 `{severity}`/`{camera}` 与 `ls_dispatch::type_text` 复用、`alerts_status_counts_sql` `"retry"` 计数、`decode_image` 尺寸/内存上限、`DiskBudget::reserve` 锁外扫盘、原生轨迹 ID 碰撞与单帧漏检恢复、`GlobalCpuCap::measure_cpu_percent` 高频饿死、`migrate()` v34 短路、`Evidence::feed` 锁外 JPEG 编码、录制启动失败排空 `stderr`、`report_summary` 告警过滤口径、`delete_camera` 孤儿清理及退役 Retina/死变量清理（新增 11 项单测）。
- **`ls-server`（19 源码文件 + `docs/openapi.json`）**：修补 LS-000 `runtime_cpu_cap` 失败路径两段撤销竞态与 Dekker 顺序在途 CPU 追踪、LS-001 自定义 `ppe_model` 缺失拒静默回退与直播/API 模式诚实状态、LS-002 同角色替换锁与 Windows `\\?\` UNC 守卫、LS-003 `VulkanAdapter::Index` 同卡 DXGI 对齐/DirectML 真实卡名/`api` 模式不覆写 `ppe.enabled`、SQLite 写锁外停机与读写分离、阻塞调用迁 `spawn_blocking`、清理旧 `read_token` 与 Retina 断言、`openapi.json` 版本对齐 `0.9.6`（新增 5 项、扩展 1 项单测）。
- **前端 `web/`（19 文件）**：修复 `Dashboard.vue` 模板 `window.location.hash` 运行时报错、全量补齐 5 页 `Array.isArray`/形状防御、统一 `gpu_paused` 跨页计数与筛选、`DetectPanel` 展示角色级 `device`/`interface`/`format` 与居中模态/动态滑块/联动禁用、清理退役 Retina/旧配对/旧人脸死代码、修复浅/深主题未定义样式与硬编码色值、消除 `/wall` 双桌面通知与补齐 `document.hidden`/防重入、重写 `smoke_webrtc.mjs`/`smoke_wall_replay.mjs`/`soak_product.mjs`/`smoke_mcp.mjs` 对齐现行路由与 LS-000（新增 `frontend_fixes.test.js`）。
- **工程化、CI、合规与文档**：修复 `smoke_rust.py` 无 GPU CI 同意作用域覆盖至 `check_lab_rules_and_assistant`/`check_close_mask` 并对齐新 `resolve_ppe_model` 契约；修复 `prepare_rust_assets.py --force`、`build_rust.py` 仅复制锁定 `onnxruntime.dll`、`sign_windows_release.ps1` LF 行尾、`rust.yml` 去除已删 `proto/**`/`ls-proto`、`acceptance_vlm.py`/`tools/e2e_smoke.py` 去除硬编码路径、`bump_version.py` 同步 `openapi.json`、`make_update_manifest.py` 去除退役 Python 包、`contract_audit.py` 去插件死分支；删除废弃 `scripts/acceptance_rust_only.py` 与 2 份无引用旧归档、清理 5 个空残留目录；同步纠偏 `NOTICE`、`SECURITY-EXCEPTIONS.md`、`docs/dev/架构设计.md`、`docs/guide/*`、`docs/releases/risk-register.md`、`AGENTS.md` §4（MSVC 默认配方 + 缓存定期清理纪律）。
- **本轮真实定向验证与缓存清理**：
  - **Rust（`stable-x86_64-pc-windows-msvc`，独立临时 `CARGO_TARGET_DIR`）**：`cargo fmt --all -- --check` **PASS（0 差异）**；`cargo clippy -p ls-infer -p ls-analyzer -p ls-ingest -p ls-store -p ls-jobs -p ls-track -p ls-server --all-targets --all-features -- -D warnings` **PASS（0 警告）**；定向单测 **45/45 passed**（`ls-analyzer` 4/4、`ls-ingest` 2/2、`ls-store` 5/5、`ls-jobs` 4/4、`ls-server` 30/30）。验证完毕已彻底删除临时 `C:\Users\User\AppData\Local\Temp\ls-target-verify`，并确认 `engine-rs/target` 不存在。
  - **前端（`web/`）**：`npx vitest run` **24/24 文件、126/126 用例全部通过**（9.15s）；`npm run build` **PASS**（491ms）；4 个改动 `.mjs` 脚本 `node --check` 全部通过。
  - **工程脚本与文档**：8 个改动 `.py` 文件 `py_compile` 全部 `rc=0`；`build_rust.py --help` / `smoke_rust.py --help` / `rust_route_coverage.py --help` 均 `rc=0`；`scripts/contract_audit.py` **PASS（159 条前端 API 匹配 197 条后端路由，`installer.iss` UTF-8 BOM 正常）**；`sign_windows_release.ps1` AST 0 错误；`assets.lock.json` JSON 校验通过；全仓 Markdown 相对链接 `0` 断链；已清理 `.ruff_cache/` 与 `scripts/__pycache__/`。
- **外部参考调研（只读）**：已完成对 BetterGI 与 March7thAssistant 的全维度工程与产品设计对照调研（涵盖通知加签/自定义 Webhook 模板、脱敏诊断包强化、硬件验证指纹持久化、更新源镜像回退与 `minisig` 验签、冷启优化建议等），成果已汇报留档，**未纳入本轮代码改动**。
- **未执行项（按用户红线）**：未改 `VERSION`（保持 `0.9.6`），未运行全量测试、双包实构建、全链路冒烟或哈希校验，未执行 `git commit`/`push`/`tag`。

**2026-12-08 · 完成 `LS-008` 前置历史过时表述清理，并核验 `LS-000`～`LS-009` 全链路收口状态。**
- 清理项：已修正 `CHANGELOG.md`（去除“CPU 回退”旧描述与“外部设备联动”遗留）、`README.md`（去除已退役“机位权限收窄”）、`docs/releases/risk-register.md`（将 `engine.py`/`_ACCEL_LOCK` 与模型入库口径更新为现行 `ls-infer::ort_session` DirectML 串行保护及 `assets.lock.json` 随包分发）。不改动 `VERSION`（保持 `0.9.6`），未运行全量/冒烟/哈希校验，未执行提交/推送/发版。

**2026-12-08 · LS-004A（统一 Windows 双包脚本/CI 与冒烟契约修复）已完成并定向验证；LS-004B（构建双包/冒烟/门禁）按用户指令留待正式发布前执行。**
- `LS-004A` 改动：`scripts/build_rust.py` 统一单一 staging（`Resources/dist/rust/labsentinel-server`）与 `labsentinel-rust-<VERSION>-<YYYYMMDD>.zip` 命名，Windows x64 默认带锁定 `ncnn-windows-x64.zip`（新增 `--no-vulkan` 可选跳过）并修正 `README.txt` 中 `onnxruntime.dll`/`vulkan/` 描述；`.github/workflows/release.yml` 去掉 `publish_preview_096` 预览包名分叉并在安装校验补充 `vulkan\ncnn.dll.xz`；`AGENTS.md` 同步第 4 节打包说明；`scripts/smoke_rust.py` 将 `video_check` 缩略图校验从 WebP 改为 JPEG，移除直接往 DB 写 `cpu` 的旧逻辑，在 `check_vulkan_runtime` 增加裸 `backend="cpu"` 422 拦截断言及无物理 GPU 环境的 `cpu-consent` / `retry-gpu` 路径。
- 本次定向检查：`python -X utf8 -m py_compile scripts/build_rust.py scripts/smoke_rust.py` 退出码 `0`；`python -X utf8 scripts/build_rust.py --help` 退出码 `0`（已按用户指示跳过全量构建、全量测试、全链路冒烟与哈希校验）。

**2026-12-08 · LS-003 流程去伪存真、单轨迹与角色级 GPU 实况验收通过并移除，切换至 LS-004（统一 Windows 双包流水线与安全验收）。**
- `LS-003` 实测（固定拓扑 `person_detect -> ppe_local -> coat_confirm -> vlm_review` + 单源开关 `ppe.enabled`/`ppe.coat_confirm_enabled` + `tracker_mode: "bytetrack"` + 修复 `can_resume_track` 原生轨迹断言 + 按角色上报 `person_detail`/`ppe_detail` `{label, interface, format, device}` 并按 `VulkanAdapter::Index` 对齐 + 前端流程树与适配器可用性标签）：`clippy -p ls-analyzer -p ls-server --all-targets --all-features -- -D warnings` 零警告通过；`ls-analyzer` **40/40**；`ls-server::compute::tests` **11/11**；`detection_runtime_migrates_old_preferences_and_rejects_partial_writes` **1/1**；`web/` `vitest run tests/detect.test.js tests/models.test.js` **2 files / 21 passed**；`npm run build` PASS（463ms）。

**2026-12-07 · LS-002 模型替换原子化验收通过并移除，切换至 LS-003（流程去伪存真、单轨迹与角色级 GPU 实况）。**
- `LS-002` 实测（按角色互斥锁 + `models/slots/ppe-<uuid>/` 不可变槽位 + `supports_labels` 强校验 + `models_active` UNC/白名单）：`clippy -p ls-server --all-targets --all-features -- -D warnings` 零警告通过；`ls-server::compute::tests` **11/11**（新增 `ls002_ppe_upload_rejects_missing_required_labels_and_cleans_slot`、`ls002_models_active_rejects_unc_and_outside_whitelist`、`ls002_ppe_config_rejects_invalid_output_format_without_mutating_db`）。

**2026-12-07 · LS-001 识别状态诚实化与正常检查留痕验收通过并移除，切换至 LS-002（模型替换原子化）。**
- `LS-001` 实测（零新表，复用 `events`/`folder_images`/`compliance_daily`）：`ls-analyzer` **40/40**（新增 `ppe_failure_reports_error_without_polluting_compliance_unknown`）、`ls-store` **14/14**、`ls-server::worker::tests` **22/22**（新增 `ls001_broken_ppe_stops_file_worker_without_marking_completed` 与 `ls001_folder_error_keeps_pending_and_empty_compliance_logs_frames`）、`ls-server::compute::tests` **8/8**、`clippy -p ls-analyzer -p ls-store -p ls-server --all-targets --all-features -- -D warnings` 零警告通过。

**2026-12-07 · LS-000 统一 GPU／CPU 准入验收通过并移除，切换至 LS-001（识别状态与事件留痕）。**
- `LS-000` 实测：`ls-ingest::winjob` **2/2**（含 `child_spawned_before_apply_inherits_preattached_job`）、`ls-server::compute::tests` **8/8**（覆盖 5 处旁路阻断、`ppe_upload` 逻辑反转修复、两段撤销停稳再解限额）、`tests::faces` **1/1**、`unavailable_gpu_stops_file_and_folder_before_analysis --ignored` **1/1**、`clippy -p ls-ingest -p ls-server --all-targets --all-features -- -D warnings` 零警告通过。

**2026-12-07 · Swarm 辩证审查与计划修订完成，待按 LS-000 实际开工。** 本轮结合源码逐行审计修订了 `LS-000`～`LS-009`（把原 `LS-006` 拆出 `LS-009` 可选权重、将 macOS Apple Silicon 移入 Post-1.0、砍掉 `pipeline.steps` 假排序与 `checks` 新表等过度设计、明确 4A 统一打包与本机/CI 验收安全边界）。未修改任何产品代码；基线仍是当前 `main` 上含未提交改动（含 D1–D9 重构与早期 `compute.rs`/`DetectPanel.vue` 实现）的工作区，候选库 SQLite v34。下一步锁定 [任务表](task_registry.md) 的 `LS-000` 开工，入口命令见[开发顺序](task_plan.md)。

## 关键证据

| 范围 | 证据和限制 |
| --- | --- |
| 本机包与发布链分叉 | `LS-004A` 已收口统一：`build_rust.py` 在 Windows x64 默认包含锁定 `scripts/assets/ncnn-windows-x64.zip` 与根目录 `onnxruntime.dll` 进单一 staging（`Resources/dist/rust/labsentinel-server`），`release.yml` 已消除 `labsentinel-vulkan-probe` 分叉命名，`smoke_rust.py` 已对齐 D1 JPEG 缩略图与 LS-000 GPU/CPU 准入（仅运行 `py_compile` 与 `--help` 轻量校验）；同源双包实构建、全链路冒烟、`/CURRENTUSER` 隔离安装卸载及 CI `windows-latest` `/ALLUSERS` SCM + `/REMOVEDATA=1` 验收（`LS-004B`）按用户指令留待正式发布前执行。 |
| 既有验证基线与缺口 | 2026-12-17 已在当前工作区完成四路审阅修复及 `LS-010`～`LS-012` 全量实施与定向验证（两批累计 Rust MSVC `fmt` 0 差异、`clippy -D warnings` 0 警告、定向单测 45/45 + 20/20 通过；前端 Vitest 25/25 文件 133/133 通过、`npm run build` PASS；`contract_audit.py` PASS；`.gitignore` 50/50 风险屏蔽与 8 随包模型精准放行；全仓 0 断链；全部构建/工具缓存已清）。全工作区回归与双包实构建/冒烟/隔离安装卸载留待 `LS-004B` 发布前门禁执行。 |
| AMD 与受管资源 | 已有 AMD 880M 回环及四小时历史取证。较近的四路本地短测记录：3 轮启停、断流恢复、并发 ZIP 第三个请求返回 429、取消后可重试，SQLite 完整性正常，无探针子进程残留。只证明对应旧构建、夹具和工况，不重跑无变化的长稳。原始逐路数据见[四路摘要](../../Resources/验收归档/性能%20-%202026-12-05%20AMD%20四路%20Vulkan%20短测/threshold-summary.json)。 |
| GPU 错误与模型接入 | 前序定向用例覆盖无效 DXGI、无可用 GPU 时视频／文件夹暂停、明示的 CPU 限额失败。YOLO 六列声明、RT-DETR 固定张量和三个随包模型的接入已定向验证。不能据此推定所有入口经过 CPU 准入、运行中撤销安全、PPE 精度或原生跟踪可用。 |
| 取流、事件与留存 | 本地已验证 H.264/H.265 按事件触发存证及 HTTP Range；部分浏览器不解 H.265 时保留截图与原片下载。30 天保护、共享引用、配额拒写和常规事件留痕已用隔离库验证过部分路径。[触发存证证据](../../Resources/验收归档/录像%20-%202026-12-05%20本地%20H264%20与%20H265%20触发/)不是大华或乐橙现场接入证明。 |
| 白大褂与语义检索 | [白大褂固定集](../../Resources/验收归档/识别%20-%202026-12-05%20白大褂%20AMD%20Vulkan%20对照/) 119 个标注：漏检 5、未知 100、14 个明确判定中正确 8，现有权重未达门槛。语义检索前序精确 Top-30 实测 10k×768 P50 26.67 ms、P95 48.52 ms，未达 P95 <30 ms 参考值，暂不继续压；SigLIP 2 后台编码影响仍未测。 |

本轮只读取源文件、核对规划、清理旧任务和交接记录；未运行产品回归、训练、发布或操作生产数据。
