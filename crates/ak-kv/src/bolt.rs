//! etcd 的快照文件格式：bbolt（boltdb）的数据库文件。`snapshot save` 写出这个格式，所以
//! `etcdutl snapshot restore` 能用 akv 存的快照建 etcd 的数据目录；akv 也能从 etcd（或 akv）存的
//! 快照恢复（`akv --restore-snapshot`）。
//!
//! 只写 etcd 用到的那一部分：4 KiB 的页，两个 meta 页（magic、版本 2、根桶、freelist、校验和是
//! FNV-1a 64），一个空的 freelist 页，根桶的叶子页（每个桶一个元素，桶都不内联），每个桶一棵
//! B+ 树（叶子页尽量装满，放不下一个元素时用溢出页，叶子多了上面加分支页）。
//! 桶和 etcd 3.6 的一样：`key`（修订号 → mvccpb.KeyValue）、`lease`（编号 → leasepb.Lease）、
//! `meta`（consistent_index、term、压缩点、confState、storageVersion）、`members`、`cluster`、
//! `auth*`、`alarm`、`members_removed`。
use std::collections::BTreeMap;

pub const PAGE: usize = 4096;
const MAGIC: u32 = 0xED0C_DAED;
const BRANCH: u16 = 0x01;
const LEAF: u16 = 0x02;
const META: u16 = 0x04;
const FREELIST: u16 = 0x10;
const BUCKET_LEAF: u32 = 0x01;

fn fnv64a(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &x in b {
        h ^= x as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// 一个桶：键排好序的 (键, 值)
pub type Bucket = BTreeMap<Vec<u8>, Vec<u8>>;

struct Writer {
    pages: Vec<u8>,
}

impl Writer {
    fn next_id(&self) -> u64 {
        (self.pages.len() / PAGE) as u64
    }

    /// 写一页（可能带溢出页）：返回页号
    fn page(&mut self, flags: u16, count: usize, body: &[u8]) -> u64 {
        let id = self.next_id();
        let total = 16 + body.len();
        let npages = total.div_ceil(PAGE).max(1);
        let mut p = Vec::with_capacity(npages * PAGE);
        p.extend_from_slice(&id.to_le_bytes());
        p.extend_from_slice(&flags.to_le_bytes());
        p.extend_from_slice(&(count as u16).to_le_bytes());
        p.extend_from_slice(&((npages - 1) as u32).to_le_bytes());
        p.extend_from_slice(body);
        p.resize(npages * PAGE, 0);
        self.pages.extend_from_slice(&p);
        id
    }

    /// 叶子页的内容：先是每个元素的 16 字节（flags、pos、ksize、vsize），后面是键和值
    fn leaf(&mut self, items: &[(&[u8], &[u8], u32)]) -> u64 {
        let mut head = Vec::new();
        let mut data = Vec::new();
        let n = items.len();
        for (i, (k, v, flags)) in items.iter().enumerate() {
            let pos = (n - i) * 16 + data.len();
            head.extend_from_slice(&flags.to_le_bytes());
            head.extend_from_slice(&(pos as u32).to_le_bytes());
            head.extend_from_slice(&(k.len() as u32).to_le_bytes());
            head.extend_from_slice(&(v.len() as u32).to_le_bytes());
            data.extend_from_slice(k);
            data.extend_from_slice(v);
        }
        head.extend_from_slice(&data);
        self.page(LEAF, n, &head)
    }

    fn branch(&mut self, items: &[(Vec<u8>, u64)]) -> u64 {
        let mut head = Vec::new();
        let mut data = Vec::new();
        let n = items.len();
        for (i, (k, pg)) in items.iter().enumerate() {
            let pos = (n - i) * 16 + data.len();
            head.extend_from_slice(&(pos as u32).to_le_bytes());
            head.extend_from_slice(&(k.len() as u32).to_le_bytes());
            head.extend_from_slice(&pg.to_le_bytes());
            data.extend_from_slice(k);
        }
        head.extend_from_slice(&data);
        self.page(BRANCH, n, &head)
    }

    /// 一棵 B+ 树：返回根页号
    fn tree(&mut self, items: &[(&[u8], &[u8], u32)]) -> u64 {
        if items.is_empty() {
            return self.leaf(&[]);
        }
        // 叶子：一页装到满（16 字节的页头）
        let mut level: Vec<(Vec<u8>, u64)> = Vec::new();
        let mut i = 0;
        while i < items.len() {
            let mut size = 16;
            let mut j = i;
            while j < items.len() {
                let add = 16 + items[j].0.len() + items[j].1.len();
                if j > i && size + add > PAGE {
                    break;
                }
                size += add;
                j += 1;
            }
            let id = self.leaf(&items[i..j]);
            level.push((items[i].0.to_vec(), id));
            i = j;
        }
        // 分支：一层层往上，直到只剩一页
        while level.len() > 1 {
            let mut up = Vec::new();
            let mut i = 0;
            while i < level.len() {
                let mut size = 16;
                let mut j = i;
                while j < level.len() {
                    let add = 16 + level[j].0.len();
                    if j > i + 1 && size + add > PAGE {
                        break;
                    }
                    size += add;
                    j += 1;
                }
                let id = self.branch(&level[i..j]);
                up.push((level[i].0.clone(), id));
                i = j;
            }
            level = up;
        }
        level[0].1
    }

    fn meta(&mut self, id: u64, root: u64, freelist: u64, high: u64, txid: u64) {
        let mut m = Vec::new();
        m.extend_from_slice(&MAGIC.to_le_bytes());
        m.extend_from_slice(&2u32.to_le_bytes());
        m.extend_from_slice(&(PAGE as u32).to_le_bytes());
        m.extend_from_slice(&0u32.to_le_bytes());
        m.extend_from_slice(&root.to_le_bytes());
        m.extend_from_slice(&0u64.to_le_bytes()); // 根桶的 sequence
        m.extend_from_slice(&freelist.to_le_bytes());
        m.extend_from_slice(&high.to_le_bytes());
        m.extend_from_slice(&txid.to_le_bytes());
        let ck = fnv64a(&m);
        m.extend_from_slice(&ck.to_le_bytes());
        let off = id as usize * PAGE;
        let p = &mut self.pages[off..off + PAGE];
        p[..8].copy_from_slice(&id.to_le_bytes());
        p[8..10].copy_from_slice(&META.to_le_bytes());
        p[16..16 + m.len()].copy_from_slice(&m);
    }
}

/// 把一组桶写成 bbolt 的数据库文件
pub fn write_db(buckets: &BTreeMap<String, Bucket>) -> Vec<u8> {
    let mut w = Writer {
        pages: vec![0u8; 2 * PAGE],
    };
    // 第 2 页：空的 freelist
    let freelist = w.page(FREELIST, 0, &[]);
    let mut roots: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for (name, b) in buckets {
        let items: Vec<(&[u8], &[u8], u32)> = b
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice(), 0))
            .collect();
        let root = w.tree(&items);
        // 桶的值：根页号 + sequence（不内联）
        let mut v = root.to_le_bytes().to_vec();
        v.extend_from_slice(&0u64.to_le_bytes());
        roots.push((name.as_bytes().to_vec(), v));
    }
    let items: Vec<(&[u8], &[u8], u32)> = roots
        .iter()
        .map(|(k, v)| (k.as_slice(), v.as_slice(), BUCKET_LEAF))
        .collect();
    let root = w.tree(&items);
    let high = w.next_id();
    w.meta(0, root, freelist, high, 0);
    w.meta(1, root, freelist, high, 1);
    w.pages
}

// ------------------------------------------------------------------ 读

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

struct Reader<'a> {
    d: &'a [u8],
    page: usize,
}

impl Reader<'_> {
    /// 一页（含溢出页）的内容，从页头开始
    fn at(&self, id: u64) -> Result<&[u8], String> {
        let off = id as usize * self.page;
        let ov = u32_at(self.d, off + 12).ok_or("page out of range")? as usize;
        self.d
            .get(off..off + (ov + 1) * self.page)
            .ok_or_else(|| format!("page {id} out of range"))
    }

    /// 一棵树（或内联桶的页）里的所有叶子元素：(flags, 键, 值)
    fn walk(
        &self,
        p: &[u8],
        out: &mut Vec<(u32, Vec<u8>, Vec<u8>)>,
        depth: u32,
    ) -> Result<(), String> {
        if depth > 64 {
            return Err("bbolt tree too deep".into());
        }
        let flags = u16_at(p, 8).ok_or("short page")?;
        let count = u16_at(p, 10).ok_or("short page")? as usize;
        for i in 0..count {
            let e = 16 + i * 16;
            if flags & BRANCH != 0 {
                let pg = u64_at(p, e + 8).ok_or("short branch")?;
                let child = self.at(pg)?;
                self.walk(child, out, depth + 1)?;
            } else if flags & LEAF != 0 {
                let fl = u32_at(p, e).ok_or("short leaf")?;
                let pos = u32_at(p, e + 4).ok_or("short leaf")? as usize;
                let ks = u32_at(p, e + 8).ok_or("short leaf")? as usize;
                let vs = u32_at(p, e + 12).ok_or("short leaf")? as usize;
                let k = p.get(e + pos..e + pos + ks).ok_or("bad leaf element")?;
                let v = p
                    .get(e + pos + ks..e + pos + ks + vs)
                    .ok_or("bad leaf element")?;
                out.push((fl, k.to_vec(), v.to_vec()));
            } else {
                return Err(format!("unexpected page flags {flags:#x}"));
            }
        }
        Ok(())
    }

    fn bucket(&self, v: &[u8]) -> Result<Vec<(u32, Vec<u8>, Vec<u8>)>, String> {
        let root = u64_at(v, 0).ok_or("short bucket header")?;
        let mut out = Vec::new();
        if root == 0 {
            // 内联桶：桶头后面就是一页
            self.walk(&v[16..], &mut out, 0)?;
        } else {
            self.walk(self.at(root)?, &mut out, 0)?;
        }
        Ok(out)
    }
}

/// 读一个 bbolt 的数据库文件（etcd 的快照去掉最后的 SHA-256 以后）：桶名 → 内容（只认顶层的桶）
pub fn read_db(d: &[u8]) -> Result<BTreeMap<String, Bucket>, String> {
    // 两个 meta 里取校验和对、txid 大的
    let mut best: Option<(u64, u64, usize)> = None;
    for id in 0..2usize {
        // meta 0 总在第 0 页；页大小从 meta 里读
        let off0 = if id == 0 {
            0
        } else {
            u32_at(d, 16 + 8).unwrap_or(PAGE as u32) as usize
        };
        let m = d
            .get(off0 + 16..off0 + 16 + 64)
            .ok_or("file too short for bbolt")?;
        if u32_at(m, 0) != Some(MAGIC) || fnv64a(&m[..56]) != u64_at(m, 56).unwrap_or(0) {
            continue;
        }
        let page = u32_at(m, 8).unwrap_or(0) as usize;
        let root = u64_at(m, 16).unwrap_or(0);
        let txid = u64_at(m, 48).unwrap_or(0);
        if best.is_none_or(|(t, _, _)| txid >= t) {
            best = Some((txid, root, page));
        }
    }
    let (_, root, page) = best.ok_or("not a bbolt database (bad meta pages)")?;
    if !(512..=65536).contains(&page) {
        return Err(format!("bad bbolt page size {page}"));
    }
    let r = Reader { d, page };
    let mut top = Vec::new();
    r.walk(r.at(root)?, &mut top, 0)?;
    let mut out = BTreeMap::new();
    for (fl, k, v) in top {
        if fl & BUCKET_LEAF == 0 {
            continue;
        }
        let items = r.bucket(&v)?;
        out.insert(
            String::from_utf8_lossy(&k).into_owned(),
            items
                .into_iter()
                .filter(|(f, _, _)| f & BUCKET_LEAF == 0)
                .map(|(_, k, v)| (k, v))
                .collect(),
        );
    }
    Ok(out)
}

// ------------------------------------------------------------------ etcd 的桶

use crate::mvcc::{KeyValue, Mvcc};
use crate::node::Member;

fn json_str(s: &str) -> String {
    crate::json::esc(s)
}

/// akv 的状态机 → etcd 3.6 的数据库文件（`snapshot save` 发的就是它，后面再加 SHA-256）
pub fn etcd_db(m: &Mvcc, members: &[Member], applied: u64, term: u64) -> Vec<u8> {
    let mut bs: BTreeMap<String, Bucket> = BTreeMap::new();
    for name in [
        "alarm",
        "auth",
        "authRoles",
        "authUsers",
        "cluster",
        "key",
        "lease",
        "members",
        "members_removed",
        "meta",
    ] {
        bs.insert(name.into(), Bucket::new());
    }
    let key = bs.get_mut("key").unwrap();
    for (k, v, _) in m.bolt_entries(m.rev) {
        key.insert(k, v);
    }
    let lease = bs.get_mut("lease").unwrap();
    for l in m.leases.values() {
        let mut e = crate::pb::Enc::new();
        e.i64(1, l.id).i64(2, l.ttl);
        lease.insert((l.id as u64).to_be_bytes().to_vec(), e.done());
    }
    let meta = bs.get_mut("meta").unwrap();
    meta.insert(b"consistent_index".to_vec(), applied.to_be_bytes().to_vec());
    meta.insert(b"term".to_vec(), term.to_be_bytes().to_vec());
    meta.insert(b"storageVersion".to_vec(), b"3.6.0".to_vec());
    let voters: Vec<String> = members
        .iter()
        .filter(|x| !x.learner)
        .map(|x| x.id.to_string())
        .collect();
    let learners: Vec<String> = members
        .iter()
        .filter(|x| x.learner)
        .map(|x| x.id.to_string())
        .collect();
    let mut cs = format!("{{\"voters\":[{}]", voters.join(","));
    if !learners.is_empty() {
        cs.push_str(&format!(",\"learners\":[{}]", learners.join(",")));
    }
    cs.push_str(",\"auto_leave\":false}");
    meta.insert(b"confState".to_vec(), cs.into_bytes());
    if m.compact_rev > 0 {
        let r = crate::mvcc::rev_key(m.compact_rev, 0, false);
        meta.insert(b"scheduledCompactRev".to_vec(), r.clone());
        meta.insert(b"finishedCompactRev".to_vec(), r);
    }
    bs.get_mut("cluster")
        .unwrap()
        .insert(b"clusterVersion".to_vec(), b"3.6.0".to_vec());
    let mem = bs.get_mut("members").unwrap();
    for x in members {
        let mut j = format!(
            "{{\"id\":{},\"peerURLs\":[{}],\"name\":{}",
            x.id,
            json_str(&format!("{}://{}", crate::tls::peer_scheme(), x.peer)),
            json_str(&x.name)
        );
        if !x.client.is_empty() {
            j.push_str(&format!(
                ",\"clientURLs\":[{}]",
                json_str(&format!("{}://{}", crate::tls::client_scheme(), x.client))
            ));
        }
        if x.learner {
            j.push_str(",\"isLearner\":true");
        }
        j.push('}');
        mem.insert(format!("{:x}", x.id).into_bytes(), j.into_bytes());
    }
    // 认证：角色和用户照写（authpb 的格式），但 akv 的密码哈希不是 bcrypt，etcd 认不了，所以用户都写成
    // 没有密码（只能用客户端证书的 CN），认证写成关着的（恢复出来的 etcd 不至于谁都进不去）
    let a = &m.auth;
    let auth = bs.get_mut("auth").unwrap();
    auth.insert(b"authRevision".to_vec(), a.revision.to_be_bytes().to_vec());
    auth.insert(b"authEnabled".to_vec(), vec![0]);
    let users = bs.get_mut("authUsers").unwrap();
    for (n, u) in &a.users {
        let mut e = crate::pb::Enc::new();
        e.str(1, n);
        for r in &u.roles {
            e.raw(3, r.as_bytes());
        }
        e.msg(4, |e| {
            e.bool(1, true);
        });
        users.insert(n.as_bytes().to_vec(), e.done());
    }
    let roles = bs.get_mut("authRoles").unwrap();
    for (n, ps) in &a.roles {
        let mut e = crate::pb::Enc::new();
        e.str(1, n);
        for p in ps {
            e.msg(2, |e| {
                e.u64(1, p.typ as u64)
                    .bytes(2, &p.key)
                    .bytes(3, &p.range_end);
            });
        }
        roles.insert(n.as_bytes().to_vec(), e.done());
    }
    write_db(&bs)
}

fn decode_kv(b: &[u8]) -> Result<KeyValue, String> {
    let mut kv = KeyValue {
        key: Vec::new(),
        create_revision: 0,
        mod_revision: 0,
        version: 0,
        value: Vec::new(),
        lease: 0,
    };
    crate::pb::each(b, |n, v| {
        match n {
            1 => kv.key = v.bytes().to_vec(),
            2 => kv.create_revision = v.i64(),
            3 => kv.mod_revision = v.i64(),
            4 => kv.version = v.i64(),
            5 => kv.value = v.bytes().to_vec(),
            6 => kv.lease = v.i64(),
            _ => {}
        }
        Ok(())
    })?;
    Ok(kv)
}

/// etcd（或 akv）存的快照文件 → akv 的状态机。文件可以带 etcdctl 加的 SHA-256（大小 % 512 == 32
/// 时校验它）。也认 akv 以前的格式（`AKVSNAP1`）。
pub fn restore_file(file: &[u8]) -> Result<Mvcc, String> {
    let mut d = file;
    if d.len() % 512 == 32 {
        let (body, sum) = d.split_at(d.len() - 32);
        if crate::grpc::sha256(body) != sum {
            return Err("snapshot SHA-256 mismatch (the file is damaged)".into());
        }
        d = body;
    }
    if d.starts_with(b"AKVSNAP1") {
        let n = u64::from_le_bytes(d[8..16].try_into().unwrap()) as usize;
        let state = d.get(16..16 + n).ok_or("truncated akv snapshot")?;
        return Mvcc::restore(state);
    }
    let bs = read_db(d)?;
    let mut m = Mvcc::new();
    let mut hist = Vec::new();
    for (k, v) in bs.get("key").ok_or("snapshot has no key bucket")? {
        if k.len() < 17 || k[8] != b'_' {
            return Err("bad revision key in the key bucket".into());
        }
        let main = i64::from_be_bytes(k[..8].try_into().unwrap());
        let sub = i64::from_be_bytes(k[9..17].try_into().unwrap());
        let tomb = k.len() == 18 && k[17] == b't';
        hist.push((main, sub, tomb, decode_kv(v)?));
    }
    let mut compact = 0;
    if let Some(meta) = bs.get("meta") {
        if let Some(r) = meta.get(b"finishedCompactRev".as_slice()) {
            if r.len() >= 8 {
                compact = i64::from_be_bytes(r[..8].try_into().unwrap());
            }
        }
    }
    let mut leases = Vec::new();
    for v in bs.get("lease").into_iter().flat_map(|b| b.values()) {
        let (mut id, mut ttl) = (0i64, 0i64);
        crate::pb::each(v, |n, x| {
            match n {
                1 => id = x.i64(),
                2 => ttl = x.i64(),
                _ => {}
            }
            Ok(())
        })?;
        leases.push((id, ttl));
    }
    m.load_history(hist, compact, &leases);
    // 角色和用户（etcd 的密码是 bcrypt，akv 认不了：用户都变成没有密码，认证关着）
    let mut auth = crate::auth::AuthStore::new();
    if let Some(r) = bs
        .get("auth")
        .and_then(|b| b.get(b"authRevision".as_slice()))
    {
        if r.len() == 8 {
            auth.revision = u64::from_be_bytes(r[..8].try_into().unwrap());
        }
    }
    for v in bs.get("authRoles").into_iter().flat_map(|b| b.values()) {
        let mut name = String::new();
        let mut perms = Vec::new();
        crate::pb::each(v, |n, x| {
            match n {
                1 => name = x.string(),
                2 => {
                    let mut p = crate::auth::Perm {
                        typ: 0,
                        key: Vec::new(),
                        range_end: Vec::new(),
                    };
                    crate::pb::each(x.bytes(), |n, y| {
                        match n {
                            1 => p.typ = y.u64().min(2) as u8,
                            2 => p.key = y.bytes().to_vec(),
                            3 => p.range_end = y.bytes().to_vec(),
                            _ => {}
                        }
                        Ok(())
                    })?;
                    perms.push(p);
                }
                _ => {}
            }
            Ok(())
        })?;
        auth.roles.insert(name, perms);
    }
    for v in bs.get("authUsers").into_iter().flat_map(|b| b.values()) {
        let mut u = crate::auth::User::default();
        let mut name = String::new();
        crate::pb::each(v, |n, x| {
            match n {
                1 => name = x.string(),
                3 => {
                    u.roles.insert(x.string());
                }
                _ => {}
            }
            Ok(())
        })?;
        auth.users.insert(name, u);
    }
    m.auth = auth;
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_and_read_back() {
        let mut bs = BTreeMap::new();
        let mut big = Bucket::new();
        for i in 0..5000u32 {
            big.insert(
                format!("k{i:06}").into_bytes(),
                vec![b'v'; (i % 300) as usize],
            );
        }
        // 一个比一页还大的值（溢出页）
        big.insert(b"zbig".to_vec(), vec![7u8; 20000]);
        bs.insert("key".to_string(), big.clone());
        bs.insert("empty".to_string(), Bucket::new());
        let mut small = Bucket::new();
        small.insert(b"a".to_vec(), b"1".to_vec());
        bs.insert("meta".to_string(), small);
        let db = write_db(&bs);
        assert_eq!(db.len() % PAGE, 0);
        let back = read_db(&db).unwrap();
        assert_eq!(back, bs);
    }

    #[test]
    fn mvcc_round_trips_through_an_etcd_snapshot() {
        use crate::mvcc::{DeleteReq, Op, PutReq, RangeReq};
        let mut m = Mvcc::new();
        let put = |m: &mut Mvcc, k: &str, v: &str, lease: i64| {
            m.apply(&Op::Put(PutReq {
                key: k.into(),
                value: v.into(),
                lease,
                ..Default::default()
            }))
        };
        let _ = m.apply(&Op::LeaseGrant { id: 7, ttl: 30 });
        for i in 0..300 {
            let _ = put(&mut m, &format!("k{}", i % 40), &format!("v{i}"), 0);
        }
        let _ = put(&mut m, "leased", "x", 7);
        let _ = m.apply(&Op::Delete(DeleteReq {
            key: b"k1".to_vec(),
            ..Default::default()
        }));
        let _ = m.apply(&Op::Compact(200));
        let _ = put(&mut m, "after", "y", 0);
        let mut file = etcd_db(&m, &[], 10, 2);
        let sum = crate::grpc::sha256(&file);
        file.extend_from_slice(&sum);
        let r = restore_file(&file).unwrap();
        assert_eq!((r.rev, r.compact_rev), (m.rev, m.compact_rev));
        let all = RangeReq {
            key: vec![0],
            range_end: vec![0],
            ..Default::default()
        };
        assert_eq!(r.range(&all).unwrap(), m.range(&all).unwrap());
        let old = RangeReq {
            revision: 250,
            ..all.clone()
        };
        assert_eq!(r.range(&old).unwrap(), m.range(&old).unwrap());
        assert_eq!(r.hash_kv(0).unwrap(), m.hash_kv(0).unwrap());
        assert_eq!(r.leases[&7].keys.len(), 1);
        // 坏了的文件
        file[100] ^= 1;
        assert!(restore_file(&file).is_err());
    }
}
