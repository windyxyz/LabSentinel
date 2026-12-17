# LabSentinel 文档索引

> 文档按用途分组。入口：仓库根 [README](../README.md)。

## guide/ — 使用与部署（面向管理员/运维）

| 文档 | 内容 |
|---|---|
| [部署指南.md](guide/部署指南.md) | Windows 部署、摄像头接入、告警配置、合规自查 |
| [部署指南-Linux.md](guide/部署指南-Linux.md) | Linux systemd 原生部署（Docker 路线已终止） |
| [安装与卸载.md](guide/安装与卸载.md) | Rust 单包：安装/升级（--archive）/回滚（--rollback）/数据位置/卸载 |
| [运维手册.md](guide/运维手册.md) | 日常运维一本通：巡检/排障/备份恢复/升级回滚/故障速查 |
| [摄像头接入Runbook.md](guide/摄像头接入Runbook.md) | 摄像头接入一条龙：预检/接线/区域规则/告警验证/24h 观察 |
| [摄像头24h验收清单.md](guide/摄像头24h验收清单.md) | 24h 稳定性验收执行表 |
| [图片文件夹接入.md](guide/图片文件夹接入.md) | 截图目录接入：关键/违规定义、配置与排障 |
| [人脸模型.md](guide/人脸模型.md) | 本地人脸比对模型准备、人员录入与合规关闭 |
| [性能验收.md](guide/性能验收.md) | 多路吞吐、帧龄、显存与同卡资源验收口径 |
| [部署FAQ.md](guide/部署FAQ.md) | 踩坑集中答疑；启动失败先看 `/api/health/ready` 的 checks |
| [杀毒软件误报说明.md](guide/杀毒软件误报说明.md) | 杀软启发式误报的用户处理指引 |
| [标注与模型迭代手册](guide/标注与模型迭代手册.md) | 抽帧、标注、训练及接入流程 |
| [快速开始.md](guide/快速开始.md) | 发布包/源码运行入口 |

## dev/ — 开发者

| 文档 | 内容 |
|---|---|
| [架构设计.md](dev/架构设计.md) | Rust 单二进制架构：控制面/分析 worker/存储/派发、模块地图、线程模型、约束 |
| [功能、接口与架构盘点](dev/功能接口与架构盘点.md) | 接口、实现、数据流和产品取舍的审查快照；现行行为以源码为准 |
| [openapi.json](openapi.json) | 现行 HTTP 接口契约；实现见接口盘点 |
| [mqtt-protocol.md](dev/mqtt-protocol.md) | MQTT 事件总线协议 v1 |
| [model-onboarding.md](dev/model-onboarding.md) | 模型接入手册（换模型零改代码） |
| [data-flywheel.md](dev/data-flywheel.md) | 数据飞轮：采集→预标注→训练→部署闭环 |
| [GLOSSARY.md](dev/GLOSSARY.md) | 领域术语表 |
| [../adr/](adr/) | 架构决策记录（0001–0012；0011 为 Rust 过渡期收口，0012 为 Vulkan 性能与兼容性证据及多后端策略修订） |

## releases/ — 发布

| 文档 | 内容 |
|---|---|
| [release-notes-v0.9.6.md](releases/release-notes-v0.9.6.md) | 0.9.6 预览版说明（历史版本见 `release-notes-v0.2.0.md`～`v0.4.0.md`） |
| [risk-register.md](releases/risk-register.md) | 风险登记册（A1 DirectML 并发死机复盘等） |
| [perf-baseline.md](releases/perf-baseline.md) | 推理性能基线（CPU/DML/Rust 各后端实测） |

## plan/ — 项目管理（活跃）

| 文档 | 内容 |
|---|---|
| [现行路线图](plan/v1.0.0-roadmap.md) | 当前工作区至 1.0.0 的产品边界与验收门槛 |
| [模型来源核对](plan/model-source-review-2026-11-24.md) | 候选权重与数据集证据 |

## maintenance/ — 维护与接力

[维护索引](maintenance/README.md)汇总从 LS-000 起的唯一任务表、当前进度和[可复制接续提示词](maintenance/接续开发提示词.md)。

## assets/

[README.md](assets/README.md)（界面截图，含 [mobile/](assets/mobile/README.md) 移动端基线）。
