//! 磁盘：预写日志（WAL）和快照，格式自己定（和 etcd 一样的思路：日志条目和硬状态按顺序追加，
//! 每条带 CRC-32C，一批只 fsync 一次）。
//!
//! - `wal/<序号>.wal`：记录是 `[长度 u32][crc32c u32][类型 u8][内容]`。类型 1 是日志条目，2 是硬状态，
//!   3 是“从这个快照接着”的标记。重放时同一个位置后来的条目覆盖前面的（跟随者截断过日志），
//!   最后一段末尾写了一半的记录（掉电）丢掉。
//! - `snap/<位置>.snap`：快照（位置、任期、配置、状态机），先写临时文件、fsync、改名，再 fsync 目录。
//!   存完快照就开一段新的 WAL（开头是快照标记、硬状态和快照之后已经写盘的条目），删掉旧的。
//!
//! 这里也放副本之间的消息编码（`encode_msg` / `decode_msg`），和日志条目用同一套编码。
use crate::codec::{crc32c, crc32c_update, Res, R, W};
use crate::raft::{ConfState, Entry, HardState, Kind, Msg, MsgType, Snapshot};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub fn enc_entry(w: &mut W, e: &Entry) {
    w.u(e.term).u(e.index).u(e.kind as u64).bytes(&e.data);
}
pub fn dec_entry(r: &mut R) -> Res<Entry> {
    Ok(Entry {
        term: r.u()?,
        index: r.u()?,
        kind: if r.u()? == 1 {
            Kind::Conf
        } else {
            Kind::Normal
        },
        data: r.vec()?,
    })
}
fn enc_conf(w: &mut W, c: &ConfState) {
    w.u(c.voters.len() as u64);
    for v in &c.voters {
        w.u(*v);
    }
    w.u(c.learners.len() as u64);
    for l in &c.learners {
        w.u(*l);
    }
}
fn dec_conf(r: &mut R) -> Res<ConfState> {
    let mut c = ConfState::default();
    for _ in 0..r.u()? {
        c.voters.insert(r.u()?);
    }
    for _ in 0..r.u()? {
        c.learners.insert(r.u()?);
    }
    Ok(c)
}
pub fn enc_snapshot(w: &mut W, s: &Snapshot) {
    w.u(s.index).u(s.term);
    enc_conf(w, &s.conf);
    w.bytes(&s.data);
}
pub fn dec_snapshot(r: &mut R) -> Res<Snapshot> {
    Ok(Snapshot {
        index: r.u()?,
        term: r.u()?,
        conf: dec_conf(r)?,
        data: r.vec()?,
    })
}

pub fn encode_msg(m: &Msg) -> Vec<u8> {
    let mut w = W::new();
    w.u(m.kind as u64)
        .u(m.from)
        .u(m.to)
        .u(m.term)
        .u(m.log_term)
        .u(m.index)
        .u(m.commit)
        .bool(m.reject)
        .u(m.reject_hint)
        .u(m.ctx);
    w.u(m.entries.len() as u64);
    for e in &m.entries {
        enc_entry(&mut w, e);
    }
    match &m.snapshot {
        None => {
            w.bool(false);
        }
        Some(s) => {
            w.bool(true);
            enc_snapshot(&mut w, s);
        }
    }
    w.b
}

pub fn decode_msg(b: &[u8]) -> Res<Msg> {
    let mut r = R::new(b);
    let kind = MsgType::from_u64(r.u()?).ok_or("unknown message type")?;
    let mut m = Msg::new(kind, 0);
    m.from = r.u()?;
    m.to = r.u()?;
    m.term = r.u()?;
    m.log_term = r.u()?;
    m.index = r.u()?;
    m.commit = r.u()?;
    m.reject = r.bool()?;
    m.reject_hint = r.u()?;
    m.ctx = r.u()?;
    let n = r.u()?;
    for _ in 0..n {
        m.entries.push(dec_entry(&mut r)?);
    }
    if r.bool()? {
        m.snapshot = Some(dec_snapshot(&mut r)?);
    }
    Ok(m)
}

const REC_ENTRY: u8 = 1;
const REC_HS: u8 = 2;
const REC_SNAP: u8 = 3;
/// 一段 WAL 超过这么大就开新的一段（只在存快照时换段；这是存快照的提示）
pub const SEGMENT_SOFT_LIMIT: u64 = 64 << 20;

pub struct Wal {
    dir: PathBuf,
    file: File,
    seq: u64,
    pub size: u64,
    buf: Vec<u8>,
    /// 关掉 fsync（只用来测试）
    pub no_sync: bool,
    /// 上一次写盘的任期和投票
    last_tv: (u64, u64),
}

/// 启动时从磁盘读到的东西。
pub struct Recovered {
    pub snapshot: Option<Snapshot>,
    pub hs: HardState,
    pub entries: Vec<Entry>,
}

fn rec(buf: &mut Vec<u8>, kind: u8, payload: &[u8]) {
    buf.extend_from_slice(&((payload.len() + 1) as u32).to_le_bytes());
    let crc = !crc32c_update(crc32c_update(!0, &[kind]), payload);
    buf.extend_from_slice(&crc.to_le_bytes());
    buf.push(kind);
    buf.extend_from_slice(payload);
}

fn sync_dir(p: &Path) {
    if let Ok(d) = File::open(p) {
        let _ = d.sync_all();
    }
}

fn seg_name(seq: u64) -> String {
    format!("{seq:016x}.wal")
}

impl Wal {
    /// 打开数据目录（没有就建），读出快照、硬状态和日志。
    pub fn open(dir: &Path) -> io::Result<(Wal, Recovered)> {
        let wal_dir = dir.join("wal");
        let snap_dir = dir.join("snap");
        fs::create_dir_all(&wal_dir)?;
        fs::create_dir_all(&snap_dir)?;
        // 最新的一个能读的快照
        let mut snaps: Vec<PathBuf> = fs::read_dir(&snap_dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "snap"))
            .collect();
        snaps.sort();
        let mut snapshot = None;
        for p in snaps.iter().rev() {
            if let Ok(s) = read_snapshot(p) {
                snapshot = Some(s);
                break;
            }
        }
        let mut segs: Vec<(u64, PathBuf)> = fs::read_dir(&wal_dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter_map(|p| {
                let n = p.file_stem()?.to_str()?;
                Some((u64::from_str_radix(n, 16).ok()?, p.clone()))
            })
            .filter(|(_, p)| p.extension().is_some_and(|x| x == "wal"))
            .collect();
        segs.sort();
        let snap_index = snapshot.as_ref().map(|s| s.index).unwrap_or(0);
        let mut hs = HardState::default();
        let mut entries: Vec<Entry> = Vec::new();
        let last_seq = segs.last().map(|(s, _)| *s).unwrap_or(0);
        let mut tail_len = 0u64;
        for (seq, p) in &segs {
            let mut data = Vec::new();
            File::open(p)?.read_to_end(&mut data)?;
            let mut at = 0usize;
            while at + 8 <= data.len() {
                let n = u32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as usize;
                let crc = u32::from_le_bytes(data[at + 4..at + 8].try_into().unwrap());
                let Some(body) = data.get(at + 8..at + 8 + n) else {
                    break;
                };
                if n == 0 || crc32c(body) != crc {
                    break;
                }
                let mut r = R::new(&body[1..]);
                match body[0] {
                    REC_ENTRY => {
                        let e = dec_entry(&mut r).map_err(io::Error::other)?;
                        if e.index <= snap_index {
                            // 快照已经包含
                        } else {
                            let first = entries.first().map(|f| f.index).unwrap_or(e.index);
                            if e.index < first {
                                entries.clear();
                            } else {
                                entries.truncate((e.index - first) as usize);
                            }
                            if entries.is_empty() && e.index != snap_index + 1 {
                                // 中间缺了：从快照之后接不上，丢掉（不该发生）
                            } else {
                                entries.push(e);
                            }
                        }
                    }
                    REC_HS => {
                        hs = HardState {
                            term: r.u().map_err(io::Error::other)?,
                            vote: r.u().map_err(io::Error::other)?,
                            commit: r.u().map_err(io::Error::other)?,
                        };
                    }
                    REC_SNAP => {}
                    _ => break,
                }
                at += 8 + n;
            }
            if *seq == last_seq {
                tail_len = at as u64;
                if at < data.len() {
                    // 写了一半的尾巴：截掉
                    let f = OpenOptions::new().write(true).open(p)?;
                    f.set_len(at as u64)?;
                    f.sync_all()?;
                }
            }
        }
        let seq = if segs.is_empty() { 1 } else { last_seq };
        let path = wal_dir.join(seg_name(seq));
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        if segs.is_empty() {
            sync_dir(&wal_dir);
        }
        let wal = Wal {
            dir: dir.to_path_buf(),
            file,
            seq,
            size: tail_len,
            buf: Vec::with_capacity(1 << 20),
            no_sync: false,
            last_tv: (hs.term, hs.vote),
        };
        Ok((
            wal,
            Recovered {
                snapshot,
                hs,
                entries,
            },
        ))
    }

    /// 追加硬状态和日志条目，一次写、一次 fsync。
    pub fn save(&mut self, hs: Option<HardState>, ents: &[Entry]) -> io::Result<()> {
        if hs.is_none() && ents.is_empty() {
            return Ok(());
        }
        self.buf.clear();
        let mut w = W::new();
        for e in ents {
            w.b.clear();
            enc_entry(&mut w, e);
            rec(&mut self.buf, REC_ENTRY, &w.b);
        }
        if let Some(h) = hs {
            w.b.clear();
            w.u(h.term).u(h.vote).u(h.commit);
            rec(&mut self.buf, REC_HS, &w.b);
        }
        self.file.write_all(&self.buf)?;
        self.size += self.buf.len() as u64;
        // 只有日志条目和任期、投票要落盘才 fsync；只变了提交位置可以晚一点（重启后会重新算出来，
        // 和 etcd 一样）
        let tv_changed = hs.is_some_and(|h| (h.term, h.vote) != self.last_tv);
        if let Some(h) = hs {
            self.last_tv = (h.term, h.vote);
        }
        if !self.no_sync && (!ents.is_empty() || tv_changed) {
            self.file.sync_data()?;
        }
        Ok(())
    }

    /// 存快照，换一段新的 WAL（带上快照之后已经写盘的条目），删掉旧的段和旧的快照。
    pub fn save_snapshot(
        &mut self,
        s: &Snapshot,
        hs: HardState,
        after: &[Entry],
    ) -> io::Result<()> {
        write_snapshot_file(&self.dir, s, self.no_sync)?;
        self.rotate(s.index, s.term, hs, after)
    }

    /// 快照文件已经写好（`write_snapshot_file`）以后：换一段新的 WAL，删掉旧的段和旧的快照。
    pub fn rotate(
        &mut self,
        index: u64,
        term: u64,
        hs: HardState,
        after: &[Entry],
    ) -> io::Result<()> {
        let snap_dir = self.dir.join("snap");
        let wal_dir = self.dir.join("wal");
        let name = format!("{index:016x}.snap");
        let s = Snapshot {
            index,
            term,
            ..Default::default()
        };
        // 新的一段 WAL
        let seq = self.seq + 1;
        let path = wal_dir.join(seg_name(seq));
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        let mut buf = Vec::new();
        let mut m = W::new();
        m.u(s.index).u(s.term);
        rec(&mut buf, REC_SNAP, &m.b);
        for e in after {
            m.b.clear();
            enc_entry(&mut m, e);
            rec(&mut buf, REC_ENTRY, &m.b);
        }
        m.b.clear();
        m.u(hs.term).u(hs.vote).u(hs.commit);
        rec(&mut buf, REC_HS, &m.b);
        file.write_all(&buf)?;
        if !self.no_sync {
            file.sync_all()?;
        }
        sync_dir(&wal_dir);
        let old_seq = self.seq;
        self.file = OpenOptions::new().append(true).open(&path)?;
        self.seq = seq;
        self.size = buf.len() as u64;
        // 旧的段和旧的快照
        for e in fs::read_dir(&wal_dir)?.flatten() {
            let p = e.path();
            if let Some(n) = p.file_stem().and_then(|n| n.to_str()) {
                if u64::from_str_radix(n, 16).is_ok_and(|x| x <= old_seq) {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        for e in fs::read_dir(&snap_dir)?.flatten() {
            let p = e.path();
            if p.file_name().is_some_and(|n| n.to_string_lossy() != name) {
                let _ = fs::remove_file(&p);
            }
        }
        Ok(())
    }
}

/// 把快照写成文件（临时文件、fsync、改名、fsync 目录）。可以在别的线程里做。
pub fn write_snapshot_file(dir: &Path, s: &Snapshot, no_sync: bool) -> io::Result<()> {
    let snap_dir = dir.join("snap");
    let mut w = W::new();
    enc_snapshot(&mut w, s);
    let crc = crc32c(&w.b);
    let name = format!("{:016x}.snap", s.index);
    let tmp = snap_dir.join(format!("{name}.tmp"));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&crc.to_le_bytes())?;
        f.write_all(&w.b)?;
        if !no_sync {
            f.sync_all()?;
        }
    }
    fs::rename(&tmp, snap_dir.join(&name))?;
    sync_dir(&snap_dir);
    Ok(())
}

fn read_snapshot(p: &Path) -> io::Result<Snapshot> {
    let mut data = Vec::new();
    File::open(p)?.read_to_end(&mut data)?;
    if data.len() < 4 {
        return Err(io::Error::other("short snapshot"));
    }
    let crc = u32::from_le_bytes(data[..4].try_into().unwrap());
    if crc32c(&data[4..]) != crc {
        return Err(io::Error::other("snapshot checksum mismatch"));
    }
    dec_snapshot(&mut R::new(&data[4..])).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(t: u64, i: u64, d: &str) -> Entry {
        Entry {
            term: t,
            index: i,
            kind: Kind::Normal,
            data: d.into(),
        }
    }

    #[test]
    fn replay_truncation_torn_tail_and_snapshot() {
        let dir = std::env::temp_dir().join(format!("akv-wal-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        {
            let (mut w, rec) = Wal::open(&dir).unwrap();
            assert!(rec.entries.is_empty());
            w.save(
                Some(HardState {
                    term: 1,
                    vote: 1,
                    commit: 0,
                }),
                &[e(1, 1, "a"), e(1, 2, "b"), e(1, 3, "c")],
            )
            .unwrap();
            // 跟随者截断：新任期从 2 重写
            w.save(
                Some(HardState {
                    term: 2,
                    vote: 2,
                    commit: 1,
                }),
                &[e(2, 2, "B")],
            )
            .unwrap();
        }
        {
            let (_w, rec) = Wal::open(&dir).unwrap();
            assert_eq!(
                rec.hs,
                HardState {
                    term: 2,
                    vote: 2,
                    commit: 1
                }
            );
            let d: Vec<_> = rec
                .entries
                .iter()
                .map(|e| String::from_utf8(e.data.clone()).unwrap())
                .collect();
            assert_eq!(d, vec!["a", "B"]);
        }
        // 写了一半的尾巴被丢掉
        {
            let seg = fs::read_dir(dir.join("wal"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let mut f = OpenOptions::new().append(true).open(&seg).unwrap();
            f.write_all(&[9, 0, 0, 0, 1, 2]).unwrap();
        }
        {
            let (mut w, rec) = Wal::open(&dir).unwrap();
            assert_eq!(rec.entries.len(), 2);
            w.save(None, &[e(2, 3, "C")]).unwrap();
            // 快照到 2，新段带上 3
            let s = Snapshot {
                index: 2,
                term: 2,
                conf: ConfState::default(),
                data: b"state".to_vec(),
            };
            w.save_snapshot(
                &s,
                HardState {
                    term: 2,
                    vote: 2,
                    commit: 3,
                },
                &[e(2, 3, "C")],
            )
            .unwrap();
            w.save(None, &[e(2, 4, "D")]).unwrap();
        }
        {
            let (_w, rec) = Wal::open(&dir).unwrap();
            assert_eq!(rec.snapshot.as_ref().unwrap().data, b"state");
            let idx: Vec<u64> = rec.entries.iter().map(|e| e.index).collect();
            assert_eq!(idx, vec![3, 4]);
            assert_eq!(fs::read_dir(dir.join("wal")).unwrap().count(), 1);
        }
        let _ = fs::remove_dir_all(&dir);
        // 消息编码往返
        let mut m = Msg::new(MsgType::App, 3);
        m.from = 1;
        m.term = 5;
        m.entries = vec![e(5, 9, "x")];
        m.snapshot = Some(Snapshot::default());
        assert_eq!(decode_msg(&encode_msg(&m)).unwrap(), m);
    }
}
