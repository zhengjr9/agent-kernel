//! akfs v1：节点本地磁盘（virtio-blk）上一个极简的文件系统。现在节点用 [`crate::akfs2`]（有目录、权限、日志），
//! 这份代码留着读旧磁盘：v2 挂载时发现 v1 的魔数就用它把文件读出来迁移过去。
//!
//! 布局（扇区 512 字节）：
//! - 扇区 0：超级块，魔数 `AKFS0001`；
//! - 扇区 1–64：目录，每项 128 字节（名字最多 100 字节、长度、起始扇区、占用扇区数），共 256 项；
//! - 扇区 65 起：数据，每个文件一段连续扇区，首次适配分配。
//!
//! 文件名就是完整路径（`/data/a.txt`），没有真正的目录：列目录按前缀过滤。写一个文件时，原来那段
//! 放得下就原地覆盖，否则先分配新的一段、写好数据、改目录项，再释放旧的，所以断电时最多丢这一次写入。
//! 磁盘上没有魔数时格式化。内核和模拟节点的单元测试共用这份代码（内存里的假磁盘）。
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

pub const SECTOR: usize = 512;
const MAGIC: &[u8; 8] = b"AKFS0001";
const DIR_START: u64 = 1;
const DIR_SECTORS: u64 = 64;
const ENTRY: usize = 128;
const PER_SECTOR: usize = SECTOR / ENTRY;
pub const MAX_ENTRIES: usize = DIR_SECTORS as usize * PER_SECTOR;
const DATA_START: u64 = DIR_START + DIR_SECTORS;
pub const MAX_NAME: usize = 100;
/// 单个文件最大 1 MiB（和控制面里的卷一样，够 Agent 用）
pub const MAX_FILE: usize = 1 << 20;

/// 块设备：按扇区读写，`buf` 的长度是扇区大小的整数倍。
pub trait BlockDev {
    fn sectors(&self) -> u64;
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), String>;
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), String>;
    /// 把之前的写入刷到持久存储（akfs v2 的日志在提交点前后调用；默认什么都不做）
    fn flush(&mut self) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    name: String,
    len: u32,
    start: u64,
    cap: u32,
}

pub struct Fs<D: BlockDev> {
    pub dev: D,
    entries: Vec<Option<Entry>>,
}

fn sectors_for(len: usize) -> u32 {
    len.div_ceil(SECTOR).max(1) as u32
}

impl<D: BlockDev> Fs<D> {
    /// 挂载；没有 akfs 时格式化。
    pub fn mount(mut dev: D) -> Result<Fs<D>, String> {
        if dev.sectors() < DATA_START + 8 {
            return Err("disk is too small for akfs".into());
        }
        let mut sb = [0u8; SECTOR];
        dev.read(0, &mut sb)?;
        if &sb[..8] != MAGIC {
            let mut sb = [0u8; SECTOR];
            sb[..8].copy_from_slice(MAGIC);
            let zero = vec![0u8; SECTOR * DIR_SECTORS as usize];
            dev.write(DIR_START, &zero)?;
            dev.write(0, &sb)?;
        }
        let mut dir = vec![0u8; SECTOR * DIR_SECTORS as usize];
        dev.read(DIR_START, &mut dir)?;
        let mut entries = Vec::with_capacity(MAX_ENTRIES);
        for i in 0..MAX_ENTRIES {
            let e = &dir[i * ENTRY..(i + 1) * ENTRY];
            if e[116] != 1 {
                entries.push(None);
                continue;
            }
            let n = e[..MAX_NAME]
                .iter()
                .position(|b| *b == 0)
                .unwrap_or(MAX_NAME);
            entries.push(Some(Entry {
                name: String::from_utf8_lossy(&e[..n]).into_owned(),
                len: u32::from_le_bytes(e[100..104].try_into().unwrap()),
                start: u64::from_le_bytes(e[104..112].try_into().unwrap()),
                cap: u32::from_le_bytes(e[112..116].try_into().unwrap()),
            }));
        }
        Ok(Fs { dev, entries })
    }

    fn find(&self, name: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.as_ref().is_some_and(|e| e.name == name))
    }

    /// 把第 i 项写回磁盘（读改写它所在的目录扇区）。
    fn flush_entry(&mut self, i: usize) -> Result<(), String> {
        let lba = DIR_START + (i / PER_SECTOR) as u64;
        let mut sec = [0u8; SECTOR];
        self.dev.read(lba, &mut sec)?;
        let off = (i % PER_SECTOR) * ENTRY;
        let e = &mut sec[off..off + ENTRY];
        e.fill(0);
        if let Some(x) = &self.entries[i] {
            e[..x.name.len()].copy_from_slice(x.name.as_bytes());
            e[100..104].copy_from_slice(&x.len.to_le_bytes());
            e[104..112].copy_from_slice(&x.start.to_le_bytes());
            e[112..116].copy_from_slice(&x.cap.to_le_bytes());
            e[116] = 1;
        }
        self.dev.write(lba, &sec)
    }

    /// 首次适配：在已用的段之间找一段够大的空闲扇区。
    fn alloc(&self, need: u32) -> Option<u64> {
        let mut used: Vec<(u64, u64)> = self
            .entries
            .iter()
            .flatten()
            .map(|e| (e.start, e.start + e.cap as u64))
            .collect();
        used.sort();
        let mut at = DATA_START;
        for (s, e) in used {
            if s >= at + need as u64 {
                return Some(at);
            }
            at = at.max(e);
        }
        (at + need as u64 <= self.dev.sectors()).then_some(at)
    }

    pub fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>, String> {
        let Some(i) = self.find(name) else {
            return Ok(None);
        };
        let e = self.entries[i].clone().unwrap();
        let mut buf = vec![0u8; e.cap as usize * SECTOR];
        self.dev.read(e.start, &mut buf)?;
        buf.truncate(e.len as usize);
        Ok(Some(buf))
    }

    pub fn write(&mut self, name: &str, data: &[u8]) -> Result<(), String> {
        if name.is_empty() || name.len() > MAX_NAME || name.as_bytes().contains(&0) {
            return Err(format!("{name}: file name too long (max {MAX_NAME} bytes)"));
        }
        if data.len() > MAX_FILE {
            return Err(format!("{name}: file too large (max {MAX_FILE} bytes)"));
        }
        let need = sectors_for(data.len());
        let mut buf = vec![0u8; need as usize * SECTOR];
        buf[..data.len()].copy_from_slice(data);
        let old = self.find(name);
        if let Some(i) = old {
            let e = self.entries[i].as_mut().unwrap();
            if e.cap >= need {
                let start = e.start;
                e.len = data.len() as u32;
                self.dev.write(start, &buf)?;
                return self.flush_entry(i);
            }
        }
        let start = self.alloc(need).ok_or("no space left on device")?;
        self.dev.write(start, &buf)?;
        let entry = Entry {
            name: name.to_string(),
            len: data.len() as u32,
            start,
            cap: need,
        };
        let i = match old {
            Some(i) => i,
            None => self
                .entries
                .iter()
                .position(Option::is_none)
                .ok_or("too many files on this disk")?,
        };
        self.entries[i] = Some(entry);
        self.flush_entry(i)
    }

    pub fn delete(&mut self, name: &str) -> Result<bool, String> {
        let Some(i) = self.find(name) else {
            return Ok(false);
        };
        self.entries[i] = None;
        self.flush_entry(i)?;
        Ok(true)
    }

    /// 前缀下的文件：(名字, 长度)，按名字排序。
    pub fn list(&self, prefix: &str) -> Vec<(String, u32)> {
        let mut v: Vec<(String, u32)> = self
            .entries
            .iter()
            .flatten()
            .filter(|e| e.name.starts_with(prefix))
            .map(|e| (e.name.clone(), e.len))
            .collect();
        v.sort();
        v
    }

    /// 删掉前缀下的所有文件，返回删了几个。
    pub fn delete_prefix(&mut self, prefix: &str) -> Result<usize, String> {
        let names: Vec<String> = self.list(prefix).into_iter().map(|(n, _)| n).collect();
        for n in &names {
            self.delete(n)?;
        }
        Ok(names.len())
    }

    /// (总字节数, 已用字节数)
    pub fn usage(&self) -> (u64, u64) {
        let total = self.dev.sectors().saturating_sub(DATA_START) * SECTOR as u64;
        let used = self
            .entries
            .iter()
            .flatten()
            .map(|e| e.cap as u64 * SECTOR as u64)
            .sum();
        (total, used)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Mem(Vec<u8>);
    impl BlockDev for Mem {
        fn sectors(&self) -> u64 {
            (self.0.len() / SECTOR) as u64
        }
        fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), String> {
            let o = lba as usize * SECTOR;
            buf.copy_from_slice(&self.0[o..o + buf.len()]);
            Ok(())
        }
        fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), String> {
            let o = lba as usize * SECTOR;
            self.0[o..o + buf.len()].copy_from_slice(buf);
            Ok(())
        }
    }

    #[test]
    fn write_read_survive_remount() {
        let mut fs = Fs::mount(Mem(vec![0; 200 * SECTOR])).unwrap();
        fs.write("/data/a.txt", b"hello").unwrap();
        fs.write("/data/b.txt", &[7u8; 1500]).unwrap();
        fs.write("/other/c", b"x").unwrap();
        assert_eq!(fs.read("/data/a.txt").unwrap().unwrap(), b"hello");
        // 变长：放不下就换一段，放得下原地覆盖
        fs.write("/data/a.txt", &[1u8; 3000]).unwrap();
        fs.write("/data/a.txt", b"short").unwrap();
        let names: Vec<String> = fs.list("/data/").into_iter().map(|x| x.0).collect();
        assert_eq!(names, ["/data/a.txt", "/data/b.txt"]);
        // 重新挂载：数据还在
        let dev = fs.dev;
        let mut fs = Fs::mount(dev).unwrap();
        assert_eq!(fs.read("/data/a.txt").unwrap().unwrap(), b"short");
        assert_eq!(fs.read("/data/b.txt").unwrap().unwrap().len(), 1500);
        assert!(fs.delete("/other/c").unwrap());
        assert_eq!(fs.read("/other/c").unwrap(), None);
        assert_eq!(fs.delete_prefix("/data/").unwrap(), 2);
        assert_eq!(fs.usage().1, 0);
    }

    #[test]
    fn space_runs_out_and_is_reused() {
        // 数据区 10 个扇区
        let mut fs = Fs::mount(Mem(vec![0; (DATA_START as usize + 10) * SECTOR])).unwrap();
        fs.write("/a", &[0u8; 4 * SECTOR]).unwrap();
        fs.write("/b", &[0u8; 4 * SECTOR]).unwrap();
        assert!(fs
            .write("/c", &[0u8; 4 * SECTOR])
            .unwrap_err()
            .contains("no space"));
        fs.delete("/a").unwrap();
        fs.write("/c", &[0u8; 3 * SECTOR]).unwrap();
        assert!(fs.write(&"x".repeat(200), b"").is_err());
    }
}
