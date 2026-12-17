# LabSentinel · 仍影响开发的发现与红线

以下是现行有效约束与未闭环边界（2026-12-17 已完成 `LS-000`～`LS-003`、`LS-004A`、四路全仓审阅缺陷收口与 `LS-010`～`LS-012` 实施验收，已解决事项不再滞留本页）；任务状态只记在[任务表](task_registry.md)，实测和证据范围只记在[进度](progress.md)。

- **跨任务硬红线（严禁回退）**：
  - **GPU/CPU 准入与 A1 串行保护**：无可用 GPU 一律默认暂停受影响推理任务并提示，仅经管理员当次知情确认且操作系统 `GlobalCpuCap`（启动预挂主进程）硬上限生效后才允许受限继续，撤销/调限失败必须严格执行两段次序（先停 `local_vlm`、worker 并等待在途 CPU 推理退出，最后解系统限额）。DirectML 会话始终遵守 A1 全局串行保护。
  - **识别状态诚实与原子模型替换**：已启用 PPE/姿态/自定义模型失效时清晰报错（不静默回退随包模型、不标完成、不污染 `compliance_daily.unknown`）；模型替换走按角色互斥锁 + 不可变槽位目录 `models/slots/` + 1 帧解码与必选标签校验 + 本地路径 UNC 守卫；正常检查继续留痕。
  - **前端契约与体验纪律**：接口解包必须校验数组/对象形状（`Array.isArray` 等）；浅/深主题严格使用 `theme.css` 设计令牌；保持固定有向拓扑与单源开关，不引入假拖拽或未实装原生轨迹宣称。
  - **范围与资源边界**：同一人窗口内重复只加本地记录，不重复送图，不合并不同人的同类违规；保留手机远程、本机免登录、MCP 独立权限、AI 复核与自然语言能力；不恢复连续录像、物理声光、旧设备配对、旧共享链接或插件；内存、队列和受管磁盘写入均有界，保护 30 天内重要证据与共享引用。
- **待外部/发布前触发项边界**：
  - `LS-004B`（实构建同源双包与隔离安装卸载验收）与 `LS-008`（正式 1.0.0 签发）须等发版指令与代码签名证书；本机仅允许 `/CURRENTUSER /DIR=<临时目录>`，严禁在开发机跑 `/ALLUSERS` SCM 或 `/REMOVEDATA=1`。
  - `LS-005`（大华/乐橙官方授权单路）、`LS-006`（Windows Intel/NVIDIA GPU 实机）、`LS-007`（候选 PPE 权重盲测，已因模型限制跳过）、`LS-009`（GGUF/SigLIP 2 权重，已因模型限制跳过）在对应外部条件就绪前不虚标支持；macOS Apple Silicon 归入 Post-1.0。
- **构建与维护备忘**：
  - 每次使用编译/测试工具链后须及时清理临时 `CARGO_TARGET_DIR`、`engine-rs/target`、`__pycache__`、`.ruff_cache` 等构建缓存，不留庞大临时产物占盘，且严禁触碰用户数据/权重/`Resources/验收归档/`。
  - `LS-010`～`LS-012` 已全部实施并移出任务表：ORT-DirectML 长期跨厂商底座加固（受管 `ort-graph-cache` 纳入 `storage.rs` 清理、硬件验证指纹缓存、慢推理显式健康告警、`onnxslim` 与 `DirectML.Debug.dll` 阻断）、通知增强（钉钉/飞书加签、Webhook 模板、邮件带图、Bark 与渠道代理 Fernet 加密脱敏）及诊断包/崩溃落盘/更新镜像回退与 `minisig` 验签均已生效；`ort_runtime.directml_dll` 在 `assets.lock.json` 中默认 `null`（沿用系统 `DirectML.dll`），后续如需锁定精简版独立 DLL 按同锁填入即可。
  - `.gitignore` 已全面屏蔽凭据/日志/崩溃转储/本地库/缓存，且精准放行全部 8 个正式随包模型资产入库（14 项训练/实验/量化/槽位残件保持拦截）。
  - `engine-rs` 存在既有 Cargo 1.100 manifest 级提示（工作区 `Cargo.toml` `authors`、`ls-ingest` `url`、`ls-track` `serde`、`ls-dispatch` `serde`，均不触发 `clippy -D warnings`），待后续需要修改对应 `Cargo.toml` 时连同 `Cargo.lock` 一并清理。
