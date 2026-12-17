# 识别模型和权重

本目录保存 Rust 服务和训练工具使用的本地权重、类别表及模型元数据。全部 8 个正式随包模型资产均随仓库分发，打包前由 `scripts/prepare_rust_assets.py` 按 `scripts/assets.lock.json` 校验哈希，再由 `scripts/build_rust.py` 复制到发行包的 `models/`：

- 人员检测：`yolo11n.onnx`（默认）、`yolo26n.onnx`（可选试用）
- 实验服与穿戴复核：`yolo11n_ppe.onnx`、`yolo11n_ppe.classes.txt`、`labcoat-confirm.onnx`
- 姿态估计：`yolo26n-pose.onnx`
- 近景口罩补充：`face_detection_yunet_2023mar.onnx`、`mask_detector.onnx`

其余训练检查点（`*.pt`）、历史/量化实验模型（`*_v1.*`、`*_xint8*.onnx`）、校准素材、实验输出及运行期槽位目录（`models/slots/`）均由 `.gitignore` 严格忽略，不随仓库提交。

模型版本和哈希见 [资产锁定清单](../scripts/assets.lock.json)，来源及许可见 [NOTICE](../NOTICE)。
