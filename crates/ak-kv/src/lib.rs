//! etcd 风格的复制键值存储（见 `docs/DESIGN.md` 的“akv”一节）。
pub mod codec;
pub mod json;
pub mod mvcc;
pub mod node;
pub mod raft;
pub mod server;
pub mod wal;
