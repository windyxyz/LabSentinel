//! ls-analyzer 库目标（ADR-0011）：纯数据面视觉分析管线，供 `ls-server` 进程内复用。
//!
//! 拆分纪律：pipeline/evidence 保持纯函数式、不引 tokio / SQLite 运行时依赖，
//! 事件出口由调用方以回调或返回值消费。

pub mod detector;
pub mod episode;
pub mod evidence;
pub mod lab_rules;
pub mod motion;
pub mod pipeline;
pub mod ppe;
