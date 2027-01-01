//! ak-controller：用 Rust 重写的精简 Kubernetes 控制面。
//!
//! - [`state`]：集群状态（相当于 etcd 里的对象，这里先放内存）
//! - [`gateway`]：节点网关，内核里的节点 agent 通过串口→TCP 连上来
//! - [`scheduler`]：过滤 + 打分的调度器，带节点健康检查和失败重排
//! - [`api`]：HTTP API（`akctl` 和外部 AI Agent 都用它）
//! - [`k8s`] / [`k8s_api`]：Kubernetes 核心子集：资源模型、控制器、REST API（CRUD、PATCH、watch、标签选择器）
//! - [`yaml`]：YAML 清单解析
//! - [`llm`]：`ask` 工具的后端
//! - [`auth`]：令牌认证和 RBAC
//! - [`persist`]：状态快照持久化
//! - [`ha`]：多副本高可用（选主 + 状态复制）
//! - [`storage`]：存储卷（PVC / PV / StorageClass）
//! - [`fed`]：多集群联邦（`akd --federation`：成员注册、分发、调度、故障转移）
//! - [`mcs`]：多集群服务的成员一侧（clusterset DNS、跨集群调用、联邦网关）
//! - [`memory`]：Agent 的记忆（按 Pod / 命名空间分作用域，持久化、复制）和对话历史
//! - [`governance`]：`spec.agent`、人工批准、审计、Hook 签名、控制面上的 Hook 点
//! - [`checkpoint`]：检查点和幂等键（Pod 重新调度后接着跑）
//! - [`uid`]：对象的 metadata.uid（创建时的随机 UUID）
//! - [`dryrun`]：`dryRun=All`（在状态的副本上处理写请求，什么都不改）
pub mod agent_api;
pub mod agentbus;
pub mod aggregator;
pub mod apf;
pub mod api;
pub mod approval_notify;
// 幂等键的大结果（分块缓存）
pub mod bigresult;
// Hook 的 kv 在控制面上的那一份（持久化、共享的键）
pub mod approvals;
pub mod auth;
pub mod cbor;
pub mod cel;
pub mod certs;
pub mod checkpoint;
pub mod conversion;
pub mod crd;
pub mod csi;
pub mod dryrun;
pub mod hookkv;
// 双栈：Pod 和 Service 的 IPv6 地址、AAAA、IPv6 的 EndpointSlice
pub mod dualstack;
pub mod egress;
pub mod eval;
pub mod exec;
pub mod extres;
pub mod fed;
pub mod fieldsel;
pub mod gateway;
pub mod governance;
pub mod ha;
pub mod harness;
pub mod harness_api;
pub mod hookpki;
pub mod hstore;
pub mod inflate;
pub mod ingress;
pub mod json;
pub mod k8s;
pub mod k8s_api;
pub mod lanes;
pub mod lease;
// type: LoadBalancer 的地址分配和转发（相当于 MetalLB）
pub mod lb;
pub mod llm;
pub mod mcp;
pub mod mcs;
pub mod memory;
pub mod model;
pub mod modelcfg;
pub mod netpol;
pub mod netsvc;
pub mod nodeport;
// 每个节点自己的地址上的 NodePort（节点转来的请求在这里选端点）
pub mod nodeports;
pub mod oci;
pub mod openapi;
pub mod overlay;
pub mod overlay_crypto;
pub mod pb;
pub mod pbx;
pub mod pdb;
pub mod persist;
pub mod placement;
pub mod portforward;
pub mod printers;
pub mod priority;
pub mod pty;
pub mod quota;
pub mod regex;
pub mod replay;
pub mod replicaset;
pub mod resources;
pub mod revision;
pub mod rv;
pub mod scheduler;
pub mod serviceaccount;
pub mod shell;
pub mod shparse;
pub mod smp;
pub mod ssa;
pub mod state;
pub mod stdio;
pub mod storage;
pub mod strict;
pub mod tokens;
pub mod toolquota;
// 模型一轮里的工具调用分批并发（harness.rs）
pub mod toolwaves;
pub mod topology;
pub mod track;
// 字段级的改动记录（Pod 的 meta / spec / output 等贵的字段，见 persist.rs 的成员序列化）
pub mod fieldtrack;
// --data-dir 的增量持久化：state.json 加追加写的改动日志 state.log
pub mod plog;
pub mod tz;
pub mod uid;
pub mod vap;
pub mod webhook;
pub mod workloads;
pub mod x509;
pub mod yaml;
// HorizontalPodAutoscaler 和指标 API（metrics.k8s.io、custom.metrics.k8s.io）
pub mod hpa;
pub mod metrics;
// API 审计日志（audit.k8s.io/v1）
pub mod audit;
// 控制面自己发的 HTTPS 请求
pub mod httpc;
// OpenID Connect 认证
pub mod oidc;
// Job 的 suspend、Indexed、podFailurePolicy、successPolicy、TTL、条件
pub mod jobx;
// 探针、preStop / postStart、优雅终止
pub mod lifecycle;
// Service 的 sessionAffinity: ClientIP、NodePort 的 externalTrafficPolicy
pub mod svcaff;
// OpenAPI v2（由 v3 的文档合成）
pub mod openapi2;
// 内置 shell 的参数展开、算术展开、test、printf
pub mod shexp;
// 内置 shell 的执行、内置命令、管道和文件描述符
pub mod shell_builtin;
pub mod shell_exec;
pub mod shell_io;
// kubectl exec / attach / port-forward 的老 SPDY/3.1 升级方式
pub mod spdy;
// Gateway API（GatewayClass、Gateway、HTTPRoute）和 akd 自带的网关控制器
pub mod gatewayapi;
// RuntimeClass（node.k8s.io/v1）和 Pod 开销
pub mod runtimeclass;
// 拓扑感知路由（EndpointSlice 的 zone / hints，trafficDistribution）
pub mod topohints;
// 临时容器（pods/ephemeralcontainers，kubectl debug）
pub mod ephemeral;

use std::sync::{Arc, Mutex};

pub type Shared = Arc<Mutex<state::State>>;

pub fn new_state() -> Shared {
    Arc::new(Mutex::new(state::State::default()))
}
