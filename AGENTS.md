# AGENTS.md — LabSentinel 接力开发规范

> 本文件为跨工具/跨模型接力开发的根规则，每次新会话或切换模型时须**全文读取**。

## 1. 仓库与架构基线

- **项目**：LabSentinel（实验室安全视觉监控，Windows 优先）
- **主线仓库**：`D:\User\Desktop\TOOLS\监控识别`（仅保留 `main` 分支，Git 提交者统一为 `windyxyz <siyuan060203@163.com>`）
- **架构基线与唯一现行路线图**：[当前工作区 → 1.0.0](docs/plan/v1.0.0-roadmap.md)。编号从 LS-000 开始；唯一状态源是[任务表](docs/maintenance/task_registry.md)。旧任务编号不能作为开工指令。切换工具可直接复制[接续开发提示词](docs/maintenance/接续开发提示词.md)。
  - **唯一产品运行时**：`engine-rs/`（Rust 单二进制 `labsentinel-server.exe`、`web/` 静态资源、`onnxruntime.dll`（ORT-DirectML）、经校验的锁定 Vulkan/ncnn 运行时（Windows x64 统一双包见 `LS-004`）及 `scripts/prepare_rust_assets.py` 随包权重与类表清单，含人员/PPE/复核/姿态/口罩/人脸）。
  - **前端**：`web/`（Vue 3 + Vite + Vitest）
  - **开发支具（不进发行包）**：`tools/`（模型训练/预标注，永久保留 Python）、`scripts/`（构建/打包/验收）
  - **已退役/终止**：Python 产品服务器、Docker、Flutter/Android、gRPC sidecar、物理声光、连续录像、Retina、插件、浏览器密码墙/设备配对；不做 VM/Tauri。GPU 接口不预先限定；额外运行时按现行路线图验收后才纳入发行包。被取代且确认无有效引用的实现、文档、工具和生成物直接删，不另建归档。

## 2. 接力开发强制协议

### 2.1 会话启动（`relay-start`）
1. 按顺序读取（默认“摘要优先、按需深读”）：
   - `AGENTS.md`（全文）
   - `docs/maintenance/task_registry.md`（当前活跃 `Task-ID` 行）
   - `docs/maintenance/progress.md`（顶部 `Latest Handoff Snapshot`）
   - `docs/maintenance/task_plan.md`（当前 Phase 相关段落）
   - `docs/maintenance/findings.md`（约束、风险与避坑项）
   - `docs/maintenance/修改记录_会话备忘.md`（最近 1~3 条 `Session Record`）
2. 锁定**单一 `Task-ID`**，声明 `Task-Name`。没有 `ACTIVE` 时，在收到开发指令后接编号最早、条件齐备的 `READY` 项；只读审查或规划不激活产品任务。
3. 输出 `Session Context`（Developer/Branch、Task-ID/Task-Name、Active Goal、Current Phase、Next First Command、Open TODO Top3）。
4. 执行启动检查（`Get-Location`、`Get-ChildItem -Force`、`git status --short`、`python -V`），确认后再执行 `Next First Command`。

### 2.2 范围变更（`relay-scope-change`）
需求、约束或优先级变更时，先同步更新 `docs/maintenance/` 里的 `task_plan.md`、`findings.md`、`progress.md` 和 `task_registry.md`，再动代码。

### 2.3 验证红线（`relay-verify`）
- **未执行并记录真实命令与结果前，严禁宣称“已完成/已修复”。**
- 普通开发批次只运行与改动直接相关的编译检查和定向测试，只有用户明确要求时才开始本地全量回归或回归审阅。正式发布现有 CI 门禁不受这条开发约束影响。
- 不例行算哈希、跑冒烟或复验已通过且没改动的路径；若没有更小的测试能验证本次行为，再选择必要的最小实跑。哈希只在确实需要验证完整性或字节相同时使用。
- 大版本 Rust 门禁为 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --all-features -- -D warnings` 和 `cargo test --workspace --all-features`（注：CI 中 `rust.yml` 仅跑 `fmt`/`clippy`，全工作区测试在 `tests.yml` 手工或 `regression=true` 时触发）。修改 `Cargo.toml` 时连同 `Cargo.lock` 提交。
- 大版本前端门禁为 `npx vitest run` 与 `npm run build`。接口解包始终校验返回形状（`Array.isArray` 等防御，严禁未校验直接 `.field.length`）。
- 实测结果须回写 `docs/maintenance/progress.md`。

### 2.4 会话收尾（`relay-handoff-stop`）
切换工具/模型或结束会话前，在 `docs/maintenance/` 落盘：
1. 更新 `progress.md` 顶部 `Latest Handoff Snapshot`；
2. 在 `修改记录_会话备忘.md` 追加一条 `Session Record`；
3. 回写 `task_registry.md` 中对应 `Task-ID` 的状态、更新时间与下一动作；已验收完成的任务移出表，在进度中仅保留需要的证据。把依赖已满足的下一项更新为 `READY`，不重用旧编号。

## 3. 不可违背的用户决策（摘要）

1. **Rust-first**：后续产品功能与修复一律直接写 Rust + Vue，不再写 Python 产品代码。
2. **GPU 优先 + 跨厂商自动选择**：按实际物理显卡、模型和已验证的执行接口/格式自动选择，不限 Vulkan。Windows 覆盖 AMD、Intel、NVIDIA GPU；macOS Apple Silicon M 系列列入计划，未验不标支持。CPU 不列为部署目标；无可用 GPU 时默认暂停并弹出说明，仅在用户主动知情确认且可执行可调的 CPU 总占用上限后运行。每种运行环境和模型角色仅保留一个经验证的最佳默认组合；只有仍承担独有兼容或接手职责的路径才并存，确认低效或冗余且有替代再移除。
3. **运行安全与资源约束**：保留 DirectML 时不得放宽事故 A1 的串行保护。内存、队列和媒体并发有界，停止后回收；存储统一预算，避免盲目写盘，不提前删除 30 天内仍受保护的证据。
4. **产品体验原则**：配置类功能必须在网页内可改并即时生效（不让用户手改配置文件或手动重启）；教程/报错指引需详实可读；浅/深主题都必须使用设计令牌保证高对比度。
5. **发布与安装器原则**：必须产出 `zip` + Inno Setup 7 `setup.exe` 双产物；实验服 PPE 模型随包发布；卸载必须干净（含 `versions/` 与旧目录清理），用户数据默认保留；本地向 GitHub 上传 Release 资产易被代理/S302 劫持，正式发布资产走 CI `release.yml`。

## 4. 本机构建与测试配方（Windows 中文路径与缓存清理必读）

本机已就绪 **`stable-x86_64-pc-windows-msvc`**（`C:\Users\User\.cargo\bin`，配合 Visual Studio 18 Community VC Tools + Windows SDK `10.0.26100.0`），可直接使用 MSVC 默认链接器（**不必**设置旧 `w64devkit` 与 `RUSTFLAGS`）；将 `CARGO_TARGET_DIR` 指向独立临时目录，避免在中文仓库目录下产生庞大 `engine-rs/target`：

```powershell
# 推荐：MSVC 默认工具链（在 engine-rs/ 目录执行）
$env:PATH = "C:\Users\User\.cargo\bin;$env:PATH"
$env:CARGO_TARGET_DIR = "C:\Users\User\AppData\Local\Temp\ls-target-verify"

cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

- **兼容参考（旧 `w64devkit` GNU 配方）**：若在无 MSVC 环境下使用 GNU 工具链，本仓库路径含中文（`D:\User\Desktop\TOOLS\监控识别`），w64devkit 的 `ld.exe` 无法处理非 ASCII 路径下的构建产物，须显式设置：
  - `$env:PATH = "C:\Users\User\devtools\w64devkit\bin;C:\Users\User\.cargo\bin;D:\Program Files\nodejs;$env:PATH"`
  - `$env:CARGO_TARGET_DIR = "C:\Users\User\devtools\ls-target"`
  - `$env:RUSTFLAGS = "-L C:/Users/User/.rustup/toolchains/stable-x86_64-pc-windows-gnu/lib/rustlib/x86_64-pc-windows-gnu/lib/self-contained -L C:/Users/User/devtools/w64devkit/lib -C link-arg=-lucrt"`
  - 对应使用 `cargo +stable-x86_64-pc-windows-gnu ...`（打包时传 `LS_W64DEVKIT=C:/Users/User/devtools/w64devkit`）。
- **构建缓存定期清理红线**：**每次调用编译/测试工具链并完成验证后，必须及时清理临时 `CARGO_TARGET_DIR`、仓库内残留的 `engine-rs/target`、Python `__pycache__`、`.ruff_cache` 等无用构建缓存与临时产物**（如 `ls-target*`），严禁将庞大编译缓存长期滞留磁盘；清理范围严格限于构建/工具缓存，**严禁触碰用户数据、模型权重、标注数据或 `Resources/验收归档/` 等有效证据**。
- **打包（在仓库根目录执行；Windows x64 默认产出含 ORT-DirectML 与锁定 Vulkan/ncnn 运行时的统一双包，staging 固定 `Resources/dist/rust/labsentinel-server`）**：
  - MSVC 默认：`$env:CARGO_TARGET_DIR="C:\Users\User\AppData\Local\Temp\ls-target-release"; python -B -X utf8 scripts/build_rust.py --strict --zip`（完包后清理临时 target）
  - `python -B -X utf8 scripts/build_setup_exe.py`（Inno Setup 7 路径：`D:\Program Files\Inno Setup 7\ISCC.exe`）
- **前端（在 `web/` 目录执行，本机 Node 位于 `D:\Program Files\nodejs`）**：`npx vitest run`、`npm run build`
- **常见操作坑**：
  - `cargo build` 报 `os error 5` = `labsentinel-server.exe` 进程占用，先 `taskkill /IM labsentinel-server.exe /F`。
  - `cargo test -p ls-server` 不更新 debug 主二进制，端到端调试前须显式 `cargo build -p ls-server`。
  - 跑 debug 二进制时如找不到 ffmpeg，设 `LS_FFMPEG=<repo>/tools/ffmpeg/ffmpeg.exe`。
  - 多行中文源码编辑一律使用文件编辑工具，不用 shell heredoc；发中文 JSON 测试优先用 Python `urllib`，避免 cmd 编码损坏。
