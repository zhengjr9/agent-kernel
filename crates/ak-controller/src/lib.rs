//! ak-controller：用 Rust 重写的精简 Kubernetes 控制面。
//!
//! - [`state`]：集群状态（相当于 etcd 里的对象，这里先放内存）
//! - [`gateway`]：节点网关，内核里的节点 agent 通过串口→TCP 连上来
//! - [`scheduler`]：过滤 + 打分的调度器，带节点健康检查和失败重排
//! - [`api`]：HTTP API（`akctl` 和外部 AI Agent 都用它）
//! - [`k8s`]：Kubernetes 核心子集：Pod / Node / Job / Deployment 的 REST API 和控制器
//! - [`llm`]：`ask` 工具的后端
pub mod api;
pub mod gateway;
pub mod json;
pub mod k8s;
pub mod llm;
pub mod scheduler;
pub mod state;

use std::sync::{Arc, Mutex};

pub type Shared = Arc<Mutex<state::State>>;

pub fn new_state() -> Shared {
    Arc::new(Mutex::new(state::State::default()))
}
