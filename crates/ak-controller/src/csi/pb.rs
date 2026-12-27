//! CSI v1 的 protobuf 消息（手写编解码，只有 akd 用到的消息和字段；字段号照 csi.proto v1.9）。
use super::grpc::{call, Endpoint, Error};
use std::time::Duration;

/// 一个消息的编码器（proto3：零值省略）
#[derive(Default, Clone)]
pub struct W(pub Vec<u8>);

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

impl W {
    pub fn new() -> W {
        W(Vec::new())
    }
    fn key(&mut self, f: u32, wt: u8) {
        varint(&mut self.0, (u64::from(f) << 3) | u64::from(wt));
    }
    pub fn bytes(mut self, f: u32, b: &[u8]) -> W {
        if !b.is_empty() {
            self.key(f, 2);
            varint(&mut self.0, b.len() as u64);
            self.0.extend_from_slice(b);
        }
        self
    }
    pub fn str(self, f: u32, s: &str) -> W {
        self.bytes(f, s.as_bytes())
    }
    /// 嵌套消息（空消息也要写出来：oneof 的 block / mount 靠它表示）
    pub fn msg(mut self, f: u32, m: W) -> W {
        self.key(f, 2);
        varint(&mut self.0, m.0.len() as u64);
        self.0.extend_from_slice(&m.0);
        self
    }
    pub fn int(mut self, f: u32, v: u64) -> W {
        if v != 0 {
            self.key(f, 0);
            varint(&mut self.0, v);
        }
        self
    }
    pub fn bool(self, f: u32, v: bool) -> W {
        self.int(f, u64::from(v))
    }
    /// map<string, string>：每一项是一个 {1: key, 2: value} 消息
    pub fn map(mut self, f: u32, m: &[(String, String)]) -> W {
        for (k, v) in m {
            self = self.msg(f, W::new().str(1, k).str(2, v));
        }
        self
    }
}

#[derive(Debug, Clone, Copy)]
pub enum V<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

/// 一个消息里的字段（不认识的线型报错）
pub fn fields(mut b: &[u8]) -> Result<Vec<(u32, V<'_>)>, String> {
    fn rd(b: &mut &[u8]) -> Result<u64, String> {
        let mut v = 0u64;
        for i in 0..10 {
            let (&c, rest) = b.split_first().ok_or("truncated protobuf")?;
            *b = rest;
            v |= u64::from(c & 0x7f) << (7 * i);
            if c & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err("bad varint".into())
    }
    let mut out = Vec::new();
    while !b.is_empty() {
        let key = rd(&mut b)?;
        let f = (key >> 3) as u32;
        match key & 7 {
            0 => out.push((f, V::Int(rd(&mut b)?))),
            1 => {
                let v = b.get(..8).ok_or("truncated protobuf")?;
                out.push((f, V::Int(u64::from_le_bytes(v.try_into().unwrap()))));
                b = &b[8..];
            }
            5 => {
                let v = b.get(..4).ok_or("truncated protobuf")?;
                out.push((
                    f,
                    V::Int(u64::from(u32::from_le_bytes(v.try_into().unwrap()))),
                ));
                b = &b[4..];
            }
            2 => {
                let n = rd(&mut b)? as usize;
                let v = b.get(..n).ok_or("truncated protobuf")?;
                out.push((f, V::Bytes(v)));
                b = &b[n..];
            }
            w => return Err(format!("unsupported protobuf wire type {w}")),
        }
    }
    Ok(out)
}

/// 解出来的消息，按字段号取值
pub struct M<'a>(Vec<(u32, V<'a>)>);

impl<'a> M<'a> {
    pub fn parse(b: &'a [u8]) -> Result<M<'a>, Error> {
        fields(b).map(M).map_err(|e| Error {
            code: 13,
            message: format!("bad response message: {e}"),
        })
    }
    fn last(&self, f: u32) -> Option<V<'a>> {
        self.0.iter().rev().find(|(k, _)| *k == f).map(|(_, v)| *v)
    }
    pub fn str(&self, f: u32) -> String {
        match self.last(f) {
            Some(V::Bytes(b)) => String::from_utf8_lossy(b).into_owned(),
            _ => String::new(),
        }
    }
    pub fn int(&self, f: u32) -> u64 {
        match self.last(f) {
            Some(V::Int(v)) => v,
            _ => 0,
        }
    }
    pub fn msg(&self, f: u32) -> Option<M<'a>> {
        match self.last(f) {
            Some(V::Bytes(b)) => fields(b).ok().map(M),
            _ => None,
        }
    }
    pub fn msgs(&self, f: u32) -> Vec<M<'a>> {
        self.0
            .iter()
            .filter(|(k, _)| *k == f)
            .filter_map(|(_, v)| match v {
                V::Bytes(b) => fields(b).ok().map(M),
                _ => None,
            })
            .collect()
    }
    pub fn map(&self, f: u32) -> Vec<(String, String)> {
        self.msgs(f).iter().map(|e| (e.str(1), e.str(2))).collect()
    }
}

// ------------------------------------------------------------------ 消息

/// 卷的访问方式（VolumeCapability）
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Cap {
    /// AccessMode.Mode：1 SINGLE_NODE_WRITER、2 SINGLE_NODE_READER_ONLY、3 MULTI_NODE_READER_ONLY、
    /// 4 MULTI_NODE_SINGLE_WRITER、5 MULTI_NODE_MULTI_WRITER、7 SINGLE_NODE_MULTI_WRITER
    pub mode: u64,
    pub fs_type: String,
    pub mount_flags: Vec<String>,
}

impl Cap {
    fn w(&self) -> W {
        let mut mount = W::new().str(1, &self.fs_type);
        for f in &self.mount_flags {
            mount = mount.str(2, f);
        }
        W::new().msg(2, mount).msg(3, W::new().int(1, self.mode))
    }
}

/// 一个卷（CreateVolumeResponse.volume）
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Volume {
    pub capacity: u64,
    pub id: String,
    pub context: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    pub size: u64,
    pub id: String,
    pub source: String,
    /// creation_time（unix 秒和纳秒）
    pub created: (u64, u64),
    pub ready: bool,
}

/// 卷的内容从哪里来（VolumeContentSource）
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    Snapshot(String),
    Volume(String),
}

const T: Duration = Duration::from_secs(15);

fn rpc(ep: &Endpoint, m: &str, req: W) -> Result<Vec<u8>, Error> {
    call(ep, m, &req.0, T)
}

pub fn plugin_info(ep: &Endpoint) -> Result<(String, String), Error> {
    let b = rpc(ep, "/csi.v1.Identity/GetPluginInfo", W::new())?;
    let m = M::parse(&b)?;
    Ok((m.str(1), m.str(2)))
}

/// GetPluginCapabilities：(有 Controller 服务, 能在线扩容)
pub fn plugin_caps(ep: &Endpoint) -> Result<(bool, bool), Error> {
    let b = rpc(ep, "/csi.v1.Identity/GetPluginCapabilities", W::new())?;
    let m = M::parse(&b)?;
    let mut controller = false;
    let mut online = false;
    for c in m.msgs(1) {
        if let Some(s) = c.msg(1) {
            controller |= s.int(1) == 1;
        }
        if let Some(v) = c.msg(2) {
            online |= v.int(1) == 1;
        }
    }
    Ok((controller, online))
}

pub fn probe(ep: &Endpoint) -> Result<bool, Error> {
    let b = rpc(ep, "/csi.v1.Identity/Probe", W::new())?;
    let m = M::parse(&b)?;
    // ready 没写时按准备好了算（规范如此）
    Ok(m.msg(1).is_none_or(|r| r.int(1) == 1))
}

fn rpc_types(b: &[u8]) -> Result<Vec<u64>, Error> {
    let m = M::parse(b)?;
    Ok(m.msgs(1)
        .iter()
        .filter_map(|c| c.msg(1).map(|r| r.int(1)))
        .collect())
}

/// ControllerGetCapabilities 的 RPC 类型：1 CREATE_DELETE_VOLUME、2 PUBLISH_UNPUBLISH_VOLUME、
/// 5 CREATE_DELETE_SNAPSHOT、7 CLONE_VOLUME、9 EXPAND_VOLUME、13 SINGLE_NODE_MULTI_WRITER
pub fn controller_caps(ep: &Endpoint) -> Result<Vec<u64>, Error> {
    rpc_types(&rpc(
        ep,
        "/csi.v1.Controller/ControllerGetCapabilities",
        W::new(),
    )?)
}

/// NodeGetCapabilities：1 STAGE_UNSTAGE_VOLUME、3 EXPAND_VOLUME
pub fn node_caps(ep: &Endpoint) -> Result<Vec<u64>, Error> {
    rpc_types(&rpc(ep, "/csi.v1.Node/NodeGetCapabilities", W::new())?)
}

pub fn node_info(ep: &Endpoint) -> Result<String, Error> {
    let b = rpc(ep, "/csi.v1.Node/NodeGetInfo", W::new())?;
    Ok(M::parse(&b)?.str(1))
}

fn volume(m: &M<'_>) -> Volume {
    Volume {
        capacity: m.int(1),
        id: m.str(2),
        context: m.map(3),
    }
}

pub fn create_volume(
    ep: &Endpoint,
    name: &str,
    bytes: u64,
    caps: &[Cap],
    params: &[(String, String)],
    source: Option<&Source>,
) -> Result<Volume, Error> {
    let mut r = W::new().str(1, name).msg(2, W::new().int(1, bytes));
    for c in caps {
        r = r.msg(3, c.w());
    }
    r = r.map(4, params);
    if let Some(src) = source {
        r = r.msg(
            6,
            match src {
                Source::Snapshot(id) => W::new().msg(1, W::new().str(1, id)),
                Source::Volume(id) => W::new().msg(2, W::new().str(1, id)),
            },
        );
    }
    let b = rpc(ep, "/csi.v1.Controller/CreateVolume", r)?;
    let m = M::parse(&b)?;
    let v = m.msg(1).map(|v| volume(&v)).unwrap_or_default();
    if v.id.is_empty() {
        return Err(Error {
            code: 13,
            message: "CreateVolume returned no volume_id".into(),
        });
    }
    Ok(v)
}

pub fn delete_volume(ep: &Endpoint, id: &str) -> Result<(), Error> {
    rpc(ep, "/csi.v1.Controller/DeleteVolume", W::new().str(1, id)).map(|_| ())
}

pub fn controller_publish(
    ep: &Endpoint,
    id: &str,
    node_id: &str,
    cap: &Cap,
    readonly: bool,
    ctx: &[(String, String)],
) -> Result<Vec<(String, String)>, Error> {
    let r = W::new()
        .str(1, id)
        .str(2, node_id)
        .msg(3, cap.w())
        .bool(4, readonly)
        .map(6, ctx);
    let b = rpc(ep, "/csi.v1.Controller/ControllerPublishVolume", r)?;
    Ok(M::parse(&b)?.map(1))
}

pub fn controller_unpublish(ep: &Endpoint, id: &str, node_id: &str) -> Result<(), Error> {
    rpc(
        ep,
        "/csi.v1.Controller/ControllerUnpublishVolume",
        W::new().str(1, id).str(2, node_id),
    )
    .map(|_| ())
}

pub fn create_snapshot(
    ep: &Endpoint,
    source: &str,
    name: &str,
    params: &[(String, String)],
) -> Result<Snapshot, Error> {
    let r = W::new().str(1, source).str(2, name).map(4, params);
    let b = rpc(ep, "/csi.v1.Controller/CreateSnapshot", r)?;
    let m = M::parse(&b)?;
    let s = m.msg(1).ok_or(Error {
        code: 13,
        message: "CreateSnapshot returned no snapshot".into(),
    })?;
    let ts = s.msg(4);
    Ok(Snapshot {
        size: s.int(1),
        id: s.str(2),
        source: s.str(3),
        created: ts.map(|t| (t.int(1), t.int(2))).unwrap_or((0, 0)),
        ready: s.int(5) == 1,
    })
}

pub fn delete_snapshot(ep: &Endpoint, id: &str) -> Result<(), Error> {
    rpc(ep, "/csi.v1.Controller/DeleteSnapshot", W::new().str(1, id)).map(|_| ())
}

/// ControllerExpandVolume：(新的大小, 还要不要节点上扩文件系统)
pub fn controller_expand(
    ep: &Endpoint,
    id: &str,
    bytes: u64,
    cap: &Cap,
) -> Result<(u64, bool), Error> {
    let r = W::new()
        .str(1, id)
        .msg(2, W::new().int(1, bytes))
        .msg(4, cap.w());
    let b = rpc(ep, "/csi.v1.Controller/ControllerExpandVolume", r)?;
    let m = M::parse(&b)?;
    Ok((m.int(1), m.int(2) == 1))
}

pub fn node_stage(
    ep: &Endpoint,
    id: &str,
    publish_ctx: &[(String, String)],
    staging: &str,
    cap: &Cap,
    ctx: &[(String, String)],
) -> Result<(), Error> {
    let r = W::new()
        .str(1, id)
        .map(2, publish_ctx)
        .str(3, staging)
        .msg(4, cap.w())
        .map(6, ctx);
    rpc(ep, "/csi.v1.Node/NodeStageVolume", r).map(|_| ())
}

pub fn node_unstage(ep: &Endpoint, id: &str, staging: &str) -> Result<(), Error> {
    rpc(
        ep,
        "/csi.v1.Node/NodeUnstageVolume",
        W::new().str(1, id).str(2, staging),
    )
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
pub fn node_publish(
    ep: &Endpoint,
    id: &str,
    publish_ctx: &[(String, String)],
    staging: &str,
    target: &str,
    cap: &Cap,
    readonly: bool,
    ctx: &[(String, String)],
) -> Result<(), Error> {
    let r = W::new()
        .str(1, id)
        .map(2, publish_ctx)
        .str(3, staging)
        .str(4, target)
        .msg(5, cap.w())
        .bool(6, readonly)
        .map(8, ctx);
    rpc(ep, "/csi.v1.Node/NodePublishVolume", r).map(|_| ())
}

pub fn node_unpublish(ep: &Endpoint, id: &str, target: &str) -> Result<(), Error> {
    rpc(
        ep,
        "/csi.v1.Node/NodeUnpublishVolume",
        W::new().str(1, id).str(2, target),
    )
    .map(|_| ())
}

pub fn node_expand(
    ep: &Endpoint,
    id: &str,
    path: &str,
    bytes: u64,
    staging: &str,
) -> Result<u64, Error> {
    let r = W::new()
        .str(1, id)
        .str(2, path)
        .msg(3, W::new().int(1, bytes))
        .str(4, staging);
    let b = rpc(ep, "/csi.v1.Node/NodeExpandVolume", r)?;
    Ok(M::parse(&b)?.int(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let cap = Cap {
            mode: 1,
            fs_type: "ext4".into(),
            mount_flags: vec!["noatime".into()],
        };
        let w = W::new()
            .str(1, "pvc-1")
            .msg(2, W::new().int(1, 1 << 30))
            .msg(3, cap.w())
            .map(4, &[("type".into(), "fast".into())])
            .bool(5, false)
            .int(6, 0);
        let m = M::parse(&w.0).unwrap();
        assert_eq!(m.str(1), "pvc-1");
        assert_eq!(m.msg(2).unwrap().int(1), 1 << 30);
        let c = m.msg(3).unwrap();
        assert_eq!(c.msg(2).unwrap().str(1), "ext4");
        assert_eq!(c.msg(3).unwrap().int(1), 1);
        assert_eq!(m.map(4), vec![("type".to_string(), "fast".to_string())]);
        // 零值省略
        assert_eq!(m.int(5), 0);
        assert!(m.0.iter().all(|(f, _)| *f != 5 && *f != 6));
        // 已知的字节：field 1 字符串 "x"
        assert_eq!(W::new().str(1, "x").0, vec![10, 1, b'x']);
        // 空的嵌套消息也写出来（BlockVolume {}）
        assert_eq!(W::new().msg(1, W::new()).0, vec![10, 0]);
    }
}
