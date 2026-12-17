# LabSentinel 离线工具

本目录不随产品发布。现行产品是 Rust/Vue；本机不训练模型。候选权重先在独立标注集对照，确需训练时在授权的外部算力运行，将新权重和来源登记带回。不要覆盖现有随包模型，不把正式测试集掺入训练。

| 工具 | 用途 |
| --- | --- |
| `download_datasets.py`、`dataset_hub.py`、`merge_datasets.py` | 下载、记录来源与许可、统一类别、按原文件/机位隔离样本。遵循项目许可与各数据/权重自身条款。 |
| `frame_sampler.py`、`preannotate.py`、`export_dataset.py` | 从获授权素材抽帧、预标注和导出。不要把生产图像随源码或公开包提交。 |
| `train_ppe.py`、`export_onnx.py`、`export_labcoat_confirm.py`、`build_vulkan_coat_head.py` | 外部训练与当前模型格式转换（`export_onnx.py` 默认调用 `onnxslim` 精简计算图，缺包时友好降级，支持 `--no-slim`；`export_labcoat_confirm.py` 支持可选 `--slim`），按 `--help` 显式指定模型、数据、输出目录，保留模型类别和版本。 |
| `eval_ppe_acceptance.py`、`eval_report.py` | 准备固定集、比较预测和真值，分别记录未知、漏检、误报、遮挡和低光结果。 |
| `list_cameras.py`、`virtual_cam_feed.py`、`camera_soak.py` | 本地输入调试和已授权的单源联调；默认不扫描全网。 |
| `vulkan_spike*.py` | 复现实验中已用的 Vulkan 对照与同卡取证，非新一轮后端选型。 |
| `e2e_smoke.py`、`golden_diff.py` | 只在需要时做隔离端到端或比较两份事件结果，不作为日常全量验证。 |

模型接入见 [标注与模型迭代手册](../docs/guide/标注与模型迭代手册.md) 和 [模型接入](../docs/dev/model-onboarding.md)；使用随包资产时以 [资产锁](../scripts/assets.lock.json) 为准。
