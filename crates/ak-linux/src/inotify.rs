//! inotify 的状态机：一个 inotify 实例的监视（按路径）和事件队列，事件的编码（`struct inotify_event`）。
//! 内核在改文件系统的系统调用成功以后调 [`Inotify::notify`]，这里决定哪些监视收到什么事件。
//!
//! 监视按规整过的绝对路径（没有符号链接）记，不是按 inode：
//! - 监视一个目录：目录里的项的事件带名字（IN_CREATE、IN_DELETE、IN_MOVED_FROM / TO、IN_MODIFY……）；
//! - 监视的对象本身的事件不带名字（IN_MODIFY、IN_ATTRIB、IN_CLOSE_*、IN_OPEN、IN_ACCESS、IN_DELETE_SELF、IN_MOVE_SELF）；
//! - 对象被删掉：IN_DELETE_SELF，然后 IN_IGNORED，监视去掉；改名：IN_MOVE_SELF，监视跟着改到新路径（下面的子路径也改）；
//! - 和 Linux 一样，队列尾巴上一样的事件合并成一个，队列满了（16384 个）放一个 IN_Q_OVERFLOW。
use crate::errno::*;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

pub const IN_ACCESS: u32 = 0x1;
pub const IN_MODIFY: u32 = 0x2;
pub const IN_ATTRIB: u32 = 0x4;
pub const IN_CLOSE_WRITE: u32 = 0x8;
pub const IN_CLOSE_NOWRITE: u32 = 0x10;
pub const IN_OPEN: u32 = 0x20;
pub const IN_MOVED_FROM: u32 = 0x40;
pub const IN_MOVED_TO: u32 = 0x80;
pub const IN_CREATE: u32 = 0x100;
pub const IN_DELETE: u32 = 0x200;
pub const IN_DELETE_SELF: u32 = 0x400;
pub const IN_MOVE_SELF: u32 = 0x800;
pub const IN_Q_OVERFLOW: u32 = 0x4000;
pub const IN_IGNORED: u32 = 0x8000;
pub const IN_ONLYDIR: u32 = 0x0100_0000;
pub const IN_DONT_FOLLOW: u32 = 0x0200_0000;
pub const IN_EXCL_UNLINK: u32 = 0x0400_0000;
pub const IN_MASK_CREATE: u32 = 0x1000_0000;
pub const IN_MASK_ADD: u32 = 0x2000_0000;
pub const IN_ISDIR: u32 = 0x4000_0000;
pub const IN_ONESHOT: u32 = 0x8000_0000;
pub const IN_ALL_EVENTS: u32 = 0xfff;
/// 只对监视的对象本身有意义的事件（目录里的项发生时不报给目录）
const SELF_ONLY: u32 = IN_DELETE_SELF | IN_MOVE_SELF;
/// 队列最多放多少个事件（Linux 的默认 max_queued_events）
pub const MAX_QUEUED: usize = 16384;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub wd: i32,
    pub mask: u32,
    pub cookie: u32,
    pub name: String,
}

impl Event {
    /// `struct inotify_event` 加名字（名字按 Linux 补 0 到 16 字节的倍数）
    pub fn encode(&self, out: &mut Vec<u8>) {
        let len = if self.name.is_empty() {
            0
        } else {
            (self.name.len() + 1).div_ceil(16) * 16
        };
        out.extend_from_slice(&self.wd.to_le_bytes());
        out.extend_from_slice(&self.mask.to_le_bytes());
        out.extend_from_slice(&self.cookie.to_le_bytes());
        out.extend_from_slice(&(len as u32).to_le_bytes());
        let at = out.len();
        out.extend_from_slice(self.name.as_bytes());
        out.resize(at + len, 0);
    }
    pub fn size(&self) -> usize {
        16 + if self.name.is_empty() {
            0
        } else {
            (self.name.len() + 1).div_ceil(16) * 16
        }
    }
}

#[derive(Debug, Clone)]
pub struct Watch {
    pub wd: i32,
    pub path: String,
    pub mask: u32,
}

#[derive(Debug, Default)]
pub struct Inotify {
    pub watches: Vec<Watch>,
    next_wd: i32,
    pub queue: VecDeque<Event>,
}

fn split(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(0) => ("/", &path[1..]),
        Some(i) => (&path[..i], &path[i + 1..]),
        None => ("/", path),
    }
}

fn under(path: &str, dir: &str) -> bool {
    path == dir
        || (path.starts_with(dir) && (dir == "/" || path.as_bytes().get(dir.len()) == Some(&b'/')))
}

impl Inotify {
    pub fn new() -> Inotify {
        Inotify::default()
    }

    /// inotify_add_watch：同一个路径已经有监视时改它的掩码（IN_MASK_ADD 时加上去，IN_MASK_CREATE 时 EEXIST）
    pub fn add_watch(&mut self, path: &str, mask: u32) -> Result<i32, i32> {
        if mask & IN_ALL_EVENTS == 0 {
            return Err(EINVAL);
        }
        if mask & IN_MASK_ADD != 0 && mask & IN_MASK_CREATE != 0 {
            return Err(EINVAL);
        }
        if let Some(w) = self.watches.iter_mut().find(|w| w.path == path) {
            if mask & IN_MASK_CREATE != 0 {
                return Err(EEXIST);
            }
            w.mask = if mask & IN_MASK_ADD != 0 {
                w.mask | mask
            } else {
                mask
            };
            return Ok(w.wd);
        }
        self.next_wd += 1;
        self.watches.push(Watch {
            wd: self.next_wd,
            path: String::from(path),
            mask,
        });
        Ok(self.next_wd)
    }

    /// inotify_rm_watch：去掉监视，队列里放一个 IN_IGNORED
    pub fn rm_watch(&mut self, wd: i32) -> Result<(), i32> {
        let i = self.watches.iter().position(|w| w.wd == wd).ok_or(EINVAL)?;
        self.watches.remove(i);
        self.push(wd, IN_IGNORED, 0, "");
        Ok(())
    }

    fn push(&mut self, wd: i32, mask: u32, cookie: u32, name: &str) {
        let e = Event {
            wd,
            mask,
            cookie,
            name: String::from(name),
        };
        if self.queue.back() == Some(&e) {
            return;
        }
        if self.queue.len() >= MAX_QUEUED {
            if self.queue.back().map(|b| b.mask) != Some(IN_Q_OVERFLOW) {
                self.queue.push_back(Event {
                    wd: -1,
                    mask: IN_Q_OVERFLOW,
                    cookie: 0,
                    name: String::new(),
                });
            }
            return;
        }
        self.queue.push_back(e);
    }

    /// 路径 `path` 上发生了 `mask`（带 IN_ISDIR 表示对象是目录）：报给监视它所在目录的（带名字）和监视它本身的（不带名字）
    pub fn notify(&mut self, path: &str, mask: u32, cookie: u32) {
        let (dir, name) = split(path);
        let ev = mask & !IN_ISDIR;
        let mut fire: Vec<(i32, u32, bool)> = Vec::new();
        for w in &self.watches {
            if ev & SELF_ONLY == 0 && w.path == dir && path != "/" && w.mask & ev != 0 {
                fire.push((w.wd, w.mask, true));
            }
            // 对象本身：创建、删除、搬进搬出是目录的事件，不报给对象
            if w.path == path
                && ev & (IN_CREATE | IN_DELETE | IN_MOVED_FROM | IN_MOVED_TO) == 0
                && w.mask & ev != 0
            {
                fire.push((w.wd, w.mask, false));
            }
        }
        for (wd, wmask, child) in fire {
            self.push(
                wd,
                mask & (ev | IN_ISDIR),
                cookie,
                if child { name } else { "" },
            );
            if wmask & IN_ONESHOT != 0 {
                let _ = self.rm_watch(wd);
            }
        }
    }

    /// 对象（以及它下面的东西）没了：监视它们的收到 IN_DELETE_SELF 和 IN_IGNORED，监视去掉
    pub fn gone(&mut self, path: &str) {
        let dead: Vec<(i32, u32)> = self
            .watches
            .iter()
            .filter(|w| under(&w.path, path))
            .map(|w| (w.wd, w.mask))
            .collect();
        for (wd, m) in dead {
            if m & IN_DELETE_SELF != 0 {
                self.push(wd, IN_DELETE_SELF, 0, "");
            }
            let _ = self.rm_watch(wd);
        }
    }

    /// 改名：监视 `from` 本身的收到 IN_MOVE_SELF；监视的路径跟着改（`from` 下面的子路径也改）
    pub fn moved(&mut self, from: &str, to: &str) {
        let mut selfs = Vec::new();
        for w in self.watches.iter_mut() {
            if under(&w.path, from) {
                if w.path == from && w.mask & IN_MOVE_SELF != 0 {
                    selfs.push(w.wd);
                }
                let rest = String::from(&w.path[from.len()..]);
                w.path = alloc::format!("{to}{rest}");
            }
        }
        for wd in selfs {
            self.push(wd, IN_MOVE_SELF, 0, "");
        }
    }

    /// read：放得下几个事件给几个；一个也放不下是 EINVAL；队列空是 EAGAIN
    pub fn read(&mut self, cap: usize) -> Result<Vec<u8>, i32> {
        let first = self.queue.front().ok_or(EAGAIN)?;
        if first.size() > cap {
            return Err(EINVAL);
        }
        let mut out = Vec::new();
        while let Some(e) = self.queue.front() {
            if out.len() + e.size() > cap {
                break;
            }
            e.encode(&mut out);
            self.queue.pop_front();
        }
        Ok(out)
    }

    /// FIONREAD：队列里事件的总字节数
    pub fn pending_bytes(&self) -> usize {
        self.queue.iter().map(|e| e.size()).sum()
    }

    /// 有没有监视落在 `path` 或者它所在的目录上（没有时内核不用费事算事件）
    pub fn interested(&self, path: &str) -> bool {
        let (dir, _) = split(path);
        self.watches
            .iter()
            .any(|w| w.path == path || w.path == dir || under(&w.path, path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_and_self_events() {
        let mut n = Inotify::new();
        let d = n.add_watch("/tmp/w", IN_ALL_EVENTS).unwrap();
        let f = n.add_watch("/tmp/w/a", IN_ATTRIB | IN_DELETE_SELF).unwrap();
        assert_ne!(d, f);
        assert_eq!(
            n.add_watch("/tmp/w", IN_CREATE | IN_MASK_CREATE),
            Err(EEXIST)
        );
        n.notify("/tmp/w/a", IN_CREATE, 0);
        n.notify("/tmp/w/a", IN_MODIFY, 0);
        n.notify("/tmp/w/a", IN_MODIFY, 0); // 和队尾一样：合并
        n.notify("/tmp/other/x", IN_CREATE, 0);
        n.notify("/tmp/w/a", IN_ATTRIB, 0);
        let evs: Vec<_> = n.queue.iter().cloned().collect();
        assert_eq!(evs.len(), 4);
        assert_eq!(
            (evs[0].wd, evs[0].mask, evs[0].name.as_str()),
            (d, IN_CREATE, "a")
        );
        assert_eq!(
            (evs[1].wd, evs[1].mask, evs[1].name.as_str()),
            (d, IN_MODIFY, "a")
        );
        assert_eq!((evs[2].wd, evs[2].name.as_str()), (d, "a"));
        assert_eq!(
            (evs[3].wd, evs[3].mask, evs[3].name.as_str()),
            (f, IN_ATTRIB, "")
        );
        let b = n.read(4096).unwrap();
        assert_eq!(b.len(), 32 * 3 + 16);
        assert_eq!(&b[16..17], b"a");
        assert_eq!(n.read(4096), Err(EAGAIN));
        n.notify("/tmp/w/a", IN_DELETE, 0);
        n.gone("/tmp/w/a");
        let evs: Vec<_> = n.queue.drain(..).collect();
        assert_eq!(evs[0].mask, IN_DELETE);
        assert_eq!((evs[1].wd, evs[1].mask), (f, IN_DELETE_SELF));
        assert_eq!((evs[2].wd, evs[2].mask), (f, IN_IGNORED));
        assert_eq!(n.watches.len(), 1);
        n.notify("/tmp/w/sub", IN_CREATE | IN_ISDIR, 0);
        assert_eq!(n.queue.pop_front().unwrap().mask, IN_CREATE | IN_ISDIR);
    }

    #[test]
    fn moves_and_small_reads() {
        let mut n = Inotify::new();
        let d = n
            .add_watch("/a", IN_MOVED_FROM | IN_MOVED_TO | IN_MOVE_SELF)
            .unwrap();
        let s = n
            .add_watch("/a/sub", IN_CREATE | IN_MOVE_SELF | IN_ONESHOT)
            .unwrap();
        n.notify("/a/x", IN_MOVED_FROM, 7);
        n.notify("/a/y", IN_MOVED_TO, 7);
        n.moved("/a/sub", "/a/sub2");
        assert_eq!(
            n.watches.iter().find(|w| w.wd == s).unwrap().path,
            "/a/sub2"
        );
        n.notify("/a/sub2/f", IN_CREATE, 0);
        // ONESHOT：报一次就去掉
        assert!(n.watches.iter().all(|w| w.wd != s));
        let evs: Vec<_> = n.queue.iter().cloned().collect();
        assert_eq!(evs[0].cookie, 7);
        assert_eq!(evs[1].cookie, 7);
        assert_eq!((evs[2].wd, evs[2].mask), (s, IN_MOVE_SELF));
        assert_eq!((evs[3].wd, evs[3].name.as_str()), (s, "f"));
        assert_eq!(evs[4].mask, IN_IGNORED);
        assert_eq!(n.read(10), Err(EINVAL));
        let one = n.read(40).unwrap();
        assert_eq!(one.len(), 32);
        assert!(n.interested("/a/q"));
        assert!(!n.interested("/b/q"));
        n.rm_watch(d).unwrap();
        assert_eq!(n.rm_watch(d), Err(EINVAL));
    }
}
