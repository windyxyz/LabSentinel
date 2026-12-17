//! ls-infer：推理层（T-325）。
//! - [`post`]：YOLO 后处理（letterbox 反变换/解码/NMS，纯 Rust，与 Python 逐位对齐）
//! - [`yolo`]：tract 纯 Rust ONNX 推理（feature=tract；无需 libclang/ORT 运行时）
//!
//! 说明：76 文档原定 ort；本机 windows-gnu 目标缺 libclang，ort-sys 无法生成绑定。
//! 采用 tract（纯 Rust）先打通真实检测→事件闭环，ort 后端保留为后续可替换实现。

pub mod post;
pub mod preprocess;

#[cfg(feature = "ort")]
pub mod embed;
#[cfg(feature = "ort")]
pub mod face;

#[cfg(feature = "ort")]
pub mod ort_session;

#[cfg(feature = "ort")]
pub mod pose;

#[cfg(all(windows, feature = "vulkan-cv"))]
#[doc(hidden)]
pub mod ncnn;
#[cfg(all(windows, feature = "vulkan-cv"))]
pub mod vulkan_assets;

/// Names owned by the disposable Vulkan pipeline cache, excluding native DLLs and models.
pub fn is_vulkan_pipeline_cache_name(name: &str) -> bool {
    name.strip_prefix("ncnn-")
        .and_then(|stem| stem.strip_suffix(".dpapi"))
        .and_then(|stem| stem.split_once("-pipelines-"))
        .is_some_and(|(hash, gpu)| {
            hash.len() == 64
                && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                && !gpu.is_empty()
                && gpu.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// Names owned by the disposable ORT optimized graph cache (`ort-<64 hex>.onnx`).
pub fn is_ort_graph_cache_name(name: &str) -> bool {
    name.strip_prefix("ort-")
        .and_then(|stem| stem.strip_suffix(".onnx"))
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

#[cfg(any(feature = "tract", feature = "ort"))]
pub mod yolo;
