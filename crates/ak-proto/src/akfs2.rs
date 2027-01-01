//! akfs v2：节点本地磁盘上的文件系统（代替只有平铺文件名的 akfs v1）。
//!
//! 有真正的目录、每个文件的属主（uid/gid）和权限位（rwx × 属主/组/其他）、大小和修改时间，
//! 靠**元数据日志 + 数据写时复制**保证崩溃安全：任何一次操作（写文件、建目录、删除、改权限）
//! 要么完整生效、要么完全没发生，断电或者直接杀掉 QEMU 以后重新挂载总能得到一致的文件系统。
//!
//! 布局（块 4 KiB = 8 个扇区）：
//! - 块 0：超级块（魔数 `AKFS0002`、各区的位置和大小）；
//! - 块 1：崩溃记录（内核 panic 时直接写这一块，不经过文件系统，见 kernel/src/crash.rs）；
//! - 日志区：一个头块 + 若干载荷块；
//! - 块位图：一位一块，1 = 占用；
//! - inode 表：每个 inode 128 字节（类型和权限、链接数、uid、gid、大小、修改/改变时间、
//!   12 个直接块、一个一级间接块、一个二级间接块，单文件最大约 4 GiB）；
//! - 数据区。目录的内容是一串目录项（inode 号、类型、名字长度、名字），整个读出来、整个写回去。
//!
//! 一次操作就是一个事务：
//! 1. 文件和目录的**数据**总是写到新分配的块上（写时复制），旧块要到提交后才释放，所以没提交前旧内容完好；
//! 2. 改过的**元数据块**（inode 表、间接块、位图）先攒在内存里；
//! 3. 提交：元数据块的新内容写进日志的载荷区 → 刷盘 → 写日志头（带所有载荷的校验和，这一写就是提交点）
//!    → 刷盘 → 把元数据块写回原位（检查点）→ 刷盘 → 清掉日志头；
//! 4. 挂载时日志头有效（魔数、校验和都对）就重放：把载荷再写回原位一次（重放是幂等的）。
//!
//! 崩在第 3 步日志头写完之前：位图里新分配的块没有落盘，等于什么都没发生；崩在之后：重放补完。
//! 单元测试在每一次磁盘写入处模拟断电（包括写了一半的块），重新挂载后检查一致性和原子性。
//!
//! 旧的 akfs v1 磁盘（魔数 `AKFS0001`）挂载时自动迁移：先把所有文件读进内存，再格式化成 v2、
//! 按原来的路径（`/a/b.txt` 变成目录 `/a` 下的文件）写回去，属主 root、权限 0644。
//! 文件太多（超过 [`MIGRATE_MAX`]）时拒绝挂载、不动磁盘，提示把磁盘备份后重新格式化。
use crate::akfs::{BlockDev, SECTOR};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

pub const BLOCK: usize = 4096;
const SPB: u64 = (BLOCK / SECTOR) as u64;
const MAGIC: &[u8; 8] = b"AKFS0002";
const JMAGIC: &[u8; 8] = b"AKJRNL01";
const CMAGIC: &[u8; 8] = b"AKCRASH1";
/// 崩溃记录所在的块
pub const CRASH_BLOCK: u64 = 1;
const INODE: usize = 128;
const IPB: u64 = (BLOCK / INODE) as u64;
const NDIRECT: u64 = 12;
const PPB: u64 = (BLOCK / 4) as u64;
pub const ROOT_INO: u32 = 1;
pub const S_IFMT: u32 = 0o170000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFDIR: u32 = 0o040000;
/// 符号链接：内容是目标路径（不解析，交给上层按自己的路径规则跟随）
pub const S_IFLNK: u32 = 0o120000;
/// socket 文件（AF_UNIX 绑定的路径：只是一个名字，没有内容）
pub const S_IFSOCK: u32 = 0o140000;
/// 符号链接目标的最大长度（和 Linux 的 PATH_MAX 一样）
pub const MAX_LINK: usize = 4095;
pub const MAX_NAME: usize = 255;
/// 日志头最多记这么多个目标块（一次操作改的元数据块数的上限）
const JMAX: usize = (BLOCK - 32) / 8;
/// 迁移 v1 磁盘时最多读进内存这么多字节
pub const MIGRATE_MAX: u64 = 64 << 20;

/// 写文件的标志（和用户态系统调用一致）
pub const O_CREATE: u32 = 1;
pub const O_TRUNC: u32 = 2;
pub const O_APPEND: u32 = 4;

/// 访问时间的规则（[`Fs::atime`]）：和 Linux 的 relatime、strictatime、noatime 一样
pub const ATIME_RELATIME: u8 = 0;
pub const ATIME_STRICT: u8 = 1;
pub const ATIME_NONE: u8 = 2;

/// 访问者身份。uid 0 是 root，不受权限位限制。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cred {
    pub uid: u32,
    pub gid: u32,
}

impl Cred {
    pub const ROOT: Cred = Cred { uid: 0, gid: 0 };
}

#[derive(Debug, Clone, PartialEq)]
pub enum FsError {
    NotFound,
    Exists,
    NotDir,
    IsDir,
    NotEmpty,
    Access,
    Perm,
    NoSpace,
    Inval(String),
    NameTooLong,
    TooBig,
    Io(String),
    Corrupt(String),
    /// 跨文件系统的硬链接、改名
    CrossDevice,
}

impl FsError {
    /// 对应的 Linux errno（用户态系统调用返回它的相反数）
    pub fn errno(&self) -> i64 {
        match self {
            FsError::Perm => 1,
            FsError::NotFound => 2,
            FsError::Io(_) | FsError::Corrupt(_) => 5,
            FsError::Access => 13,
            FsError::Exists => 17,
            FsError::NotDir => 20,
            FsError::IsDir => 21,
            FsError::Inval(_) => 22,
            FsError::TooBig => 27,
            FsError::NoSpace => 28,
            FsError::NameTooLong => 36,
            FsError::NotEmpty => 39,
            FsError::CrossDevice => 18,
        }
    }
}

impl core::fmt::Display for FsError {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self {
            FsError::NotFound => write!(f, "no such file or directory"),
            FsError::Exists => write!(f, "file exists"),
            FsError::NotDir => write!(f, "not a directory"),
            FsError::IsDir => write!(f, "is a directory"),
            FsError::NotEmpty => write!(f, "directory not empty"),
            FsError::Access => write!(f, "permission denied"),
            FsError::Perm => write!(f, "operation not permitted"),
            FsError::NoSpace => write!(f, "no space left on device"),
            FsError::Inval(m) => write!(f, "invalid argument: {m}"),
            FsError::NameTooLong => write!(f, "file name too long"),
            FsError::TooBig => write!(f, "file too large"),
            FsError::Io(m) => write!(f, "I/O error: {m}"),
            FsError::Corrupt(m) => write!(f, "filesystem is corrupt: {m}"),
            FsError::CrossDevice => write!(f, "invalid cross-device link"),
        }
    }
}

type R<T> = Result<T, FsError>;

fn io(e: String) -> FsError {
    FsError::Io(e)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stat {
    pub ino: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub size: u64,
    pub mtime: u64,
    /// 访问时间（relatime：见 [`Fs::atime`]）和状态改变时间（unix 秒）
    pub atime: u64,
    pub ctime: u64,
}

impl Stat {
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DirEntry {
    pub name: String,
    pub ino: u32,
    pub dir: bool,
    /// 符号链接
    pub link: bool,
}

#[derive(Debug, Clone, Default)]
struct Super {
    blocks: u64,
    jstart: u64,
    jblocks: u64,
    bstart: u64,
    bblocks: u64,
    istart: u64,
    iblocks: u64,
    dstart: u64,
    inodes: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Inode {
    mode: u32,
    nlink: u32,
    uid: u32,
    gid: u32,
    size: u64,
    mtime: u64,
    ctime: u64,
    direct: [u32; NDIRECT as usize],
    ind: u32,
    dind: u32,
    /// 访问时间（偏移 96；以前的盘上这里是 0，第一次读时补上）
    atime: u64,
}

fn rd32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn rd64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn wr32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn wr64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

impl Inode {
    fn decode(b: &[u8]) -> Inode {
        let mut d = [0u32; NDIRECT as usize];
        for (i, x) in d.iter_mut().enumerate() {
            *x = rd32(b, 40 + i * 4);
        }
        Inode {
            mode: rd32(b, 0),
            nlink: rd32(b, 4),
            uid: rd32(b, 8),
            gid: rd32(b, 12),
            size: rd64(b, 16),
            mtime: rd64(b, 24),
            ctime: rd64(b, 32),
            direct: d,
            ind: rd32(b, 88),
            dind: rd32(b, 92),
            atime: rd64(b, 96),
        }
    }
    fn encode(&self, b: &mut [u8]) {
        b[..INODE].fill(0);
        wr32(b, 0, self.mode);
        wr32(b, 4, self.nlink);
        wr32(b, 8, self.uid);
        wr32(b, 12, self.gid);
        wr64(b, 16, self.size);
        wr64(b, 24, self.mtime);
        wr64(b, 32, self.ctime);
        for (i, x) in self.direct.iter().enumerate() {
            wr32(b, 40 + i * 4, *x);
        }
        wr32(b, 88, self.ind);
        wr32(b, 92, self.dind);
        wr64(b, 96, self.atime);
    }
    fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }
}

/// FNV-1a 64：日志的校验和（防写了一半的块，不防恶意篡改）
fn fnv(h: u64, data: &[u8]) -> u64 {
    let mut h = h;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}
const FNV0: u64 = 0xcbf2_9ce4_8422_2325;

#[derive(Default)]
struct Txn {
    /// 改过的元数据块（块号 → 新内容）
    dirty: BTreeMap<u64, Vec<u8>>,
    /// 这次分配的块（失败时撤销）
    allocated: Vec<u64>,
    /// 这次释放的块（提交后才真的在位图里清掉，事务里不会被重新分配）
    freed: Vec<u64>,
}

/// 一个文件还没写到盘上的数据（回写的页缓存，见 [`Fs::writeback`]）
#[derive(Debug, Clone, Default)]
struct Dirty {
    /// 文件里的第几块 → 这一块的新内容（整块，文件末尾以后是 0）
    blocks: BTreeMap<u64, Vec<u8>>,
    /// 写了这些以后文件的长度和修改时间
    size: u64,
    mtime: u64,
    /// 第一次变脏的时刻（unix 秒）：过了 [`Fs::dirty_expire`] 秒由后台回写
    since: u64,
}

/// 一次回写事务最多写多少块（元数据：inode、间接块、位图块都只有几块，放得进日志）
const FLUSH_CHUNK: usize = 1024;
/// 一次设备请求最多读、写多少块（virtio-blk 一个请求 64 KiB）
const RUN_MAX: usize = 16;

/// 挂载时发生了什么
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MountInfo {
    /// 磁盘是空的（或者不认识），格式化了
    pub formatted: bool,
    /// 从 akfs v1 迁移过来的文件数
    pub migrated: Option<usize>,
    /// 重放了一个没做完检查点的事务
    pub replayed: bool,
}

pub struct Fs<D: BlockDev> {
    pub dev: D,
    sb: Super,
    bitmap: Vec<u8>,
    cache: BTreeMap<u64, Vec<u8>>,
    /// 页缓存：数据块号 → 内容（写穿：写数据时同时更新；数据总是写到新块上，所以块号对应的内容
    /// 只会在重新分配后变，那时写入会盖掉旧的缓存）。先进先出淘汰，最多 `page_cache_blocks` 块。
    pcache: BTreeMap<u64, Vec<u8>>,
    pc_order: alloc::collections::VecDeque<u64>,
    /// 页缓存的容量（块数，0 是不缓存）；默认 2048 块（8 MiB）
    pub page_cache_blocks: usize,
    /// 页缓存命中、没命中（读到设备）的次数
    pub pc_hits: u64,
    pub pc_misses: u64,
    txn: Txn,
    /// 写 mtime 用的当前时间（unix 秒），由使用方设置
    pub now: u64,
    /// 访问时间怎么记：[`ATIME_RELATIME`]（默认）、[`ATIME_STRICT`]（每次读都记）、[`ATIME_NONE`]（不记）
    pub atime: u8,
    /// 统计：读以后写了几次 atime
    pub atime_updates: u64,
    /// 回写：`write_at` 改的数据先留在内存里（[`Dirty`]），读、stat 看得到；`fsync` / [`Fs::sync`] / 卸载、
    /// 脏了超过 [`Fs::dirty_expire`] 秒（后台线程调 [`Fs::flush_expired`]）、脏块多过 [`Fs::dirty_limit`] 时
    /// 才按文件写回：每次回写是一个事务（数据写时复制到新块、相邻的块一次写，inode 和间接块进日志），
    /// 所以崩溃以后每个文件是某一次回写之后的样子，`fsync` 返回了的一定在盘上。false 时每次写直接是一个事务（以前的样子）
    pub writeback: bool,
    dirty: BTreeMap<u32, Dirty>,
    dirty_count: usize,
    /// 最多攒多少脏块（默认 1024 块，4 MiB），多了马上回写
    pub dirty_limit: usize,
    /// 脏了多少秒以后由后台回写（默认 5 秒）
    pub dirty_expire: u64,
    /// 统计：回写了几次（事务）、几块
    pub flushes: u64,
    pub flushed_blocks: u64,
    /// 预读：顺序读的时候多读后面的块（窗口从 4 块翻倍到这么多块，默认 32 块，128 KiB）
    pub readahead_max: usize,
    /// 每个文件上次读到哪一块、预读窗口多大
    ra: BTreeMap<u32, (u64, usize, u64)>,
    /// 统计：预读的块数、读数据的设备请求数
    pub ra_blocks: u64,
    pub data_reads: u64,
    /// 位图里置上的位数（算剩多少块：回写预留空间用）
    used_bits: u64,
    ino_hint: u64,
    blk_hint: u64,
    pub info: MountInfo,
}

/// 按磁盘大小算布局。
fn layout(blocks: u64) -> Option<Super> {
    if blocks < 64 {
        return None;
    }
    let jblocks = if blocks < 4096 {
        32
    } else {
        (blocks / 64).clamp(256, 1024)
    };
    let inodes = (blocks / 4).clamp(256, 1 << 20).div_ceil(IPB) * IPB;
    let iblocks = inodes / IPB;
    let bblocks = blocks.div_ceil(BLOCK as u64 * 8);
    let jstart = 2;
    let bstart = jstart + jblocks;
    let istart = bstart + bblocks;
    let dstart = istart + iblocks;
    if dstart + 16 > blocks {
        return None;
    }
    Some(Super {
        blocks,
        jstart,
        jblocks,
        bstart,
        bblocks,
        istart,
        iblocks,
        dstart,
        inodes,
    })
}

/// 把崩溃记录编码成一个块（不分配内存，内核 panic 路径用）。
pub fn encode_crash(text: &str, seq: u64, out: &mut [u8; BLOCK]) {
    out.fill(0);
    out[..8].copy_from_slice(CMAGIC);
    let n = text.len().min(BLOCK - 32);
    wr64(out, 8, seq);
    wr32(out, 16, n as u32);
    out[20] = 0; // 0 = 还没报告
    out[32..32 + n].copy_from_slice(&text.as_bytes()[..n]);
}

/// 崩溃记录所在的扇区（`CRASH_BLOCK` × 8）
pub const CRASH_SECTOR: u64 = CRASH_BLOCK * SPB;

impl<D: BlockDev> Fs<D> {
    /// 挂载：v2 就重放日志；v1 就迁移；都不是（空盘）就格式化。
    pub fn mount(mut dev: D) -> Result<Fs<D>, String> {
        let blocks = dev.sectors() / SPB;
        let mut sb = vec![0u8; BLOCK];
        if blocks < 64 {
            return Err(format!("disk is too small for akfs ({} KiB)", blocks * 4));
        }
        dev.read(0, &mut sb)?;
        if &sb[..8] == MAGIC {
            let s = Super {
                blocks: rd64(&sb, 16),
                jstart: rd64(&sb, 24),
                jblocks: rd64(&sb, 32),
                bstart: rd64(&sb, 40),
                bblocks: rd64(&sb, 48),
                istart: rd64(&sb, 56),
                iblocks: rd64(&sb, 64),
                dstart: rd64(&sb, 72),
                inodes: rd64(&sb, 80),
            };
            if s.blocks > blocks || layout(s.blocks).map(|l| l.dstart) != Some(s.dstart) {
                return Err("akfs superblock does not match the disk".into());
            }
            let mut fs = Fs::new(dev, s);
            fs.info.replayed = fs.replay().map_err(|e| e.to_string())?;
            fs.load_bitmap().map_err(|e| e.to_string())?;
            return Ok(fs);
        }
        if &sb[..8] == b"AKFS0001" {
            return Self::migrate(dev);
        }
        let mut fs = Self::format(dev)?;
        fs.info.formatted = true;
        Ok(fs)
    }

    fn new(dev: D, sb: Super) -> Fs<D> {
        Fs {
            dev,
            sb,
            bitmap: Vec::new(),
            cache: BTreeMap::new(),
            pcache: BTreeMap::new(),
            pc_order: alloc::collections::VecDeque::new(),
            page_cache_blocks: 2048,
            pc_hits: 0,
            pc_misses: 0,
            txn: Txn::default(),
            now: 0,
            atime: ATIME_RELATIME,
            atime_updates: 0,
            writeback: true,
            dirty: BTreeMap::new(),
            dirty_count: 0,
            dirty_limit: 1024,
            dirty_expire: 5,
            flushes: 0,
            flushed_blocks: 0,
            readahead_max: 32,
            ra: BTreeMap::new(),
            ra_blocks: 0,
            data_reads: 0,
            used_bits: 0,
            ino_hint: 1,
            blk_hint: 0,
            info: MountInfo::default(),
        }
    }

    /// 格式化（清掉超级块、日志头、位图、inode 表，建根目录）。
    pub fn format(mut dev: D) -> Result<Fs<D>, String> {
        let blocks = dev.sectors() / SPB;
        let s = layout(blocks).ok_or("disk is too small for akfs")?;
        // 先作废超级块：格式化到一半断电时下次挂载会重新格式化
        dev.write(0, &[0u8; BLOCK])?;
        dev.write(s.jstart * SPB, &[0u8; BLOCK])?;
        let zero = vec![0u8; BLOCK * 32];
        let mut b = s.bstart;
        while b < s.dstart {
            let n = (s.dstart - b).min(32);
            dev.write(b * SPB, &zero[..n as usize * BLOCK])?;
            b += n;
        }
        let mut fs = Fs::new(dev, s.clone());
        fs.bitmap = vec![0u8; (s.blocks as usize).div_ceil(8)];
        for b in 0..s.dstart {
            fs.set_bit(b, true);
        }
        // 位图里超出磁盘的位标成占用
        for b in s.blocks..(fs.bitmap.len() as u64 * 8) {
            fs.set_bit(b, true);
        }
        let root = Inode {
            mode: S_IFDIR | 0o755,
            nlink: 2,
            ..Inode::default()
        };
        // 位图直接写（格式化不经过日志：超级块最后才写，中途断电下次挂载会重新格式化）
        for i in 0..s.bblocks {
            let st = (i as usize) * BLOCK;
            let mut blk = vec![0u8; BLOCK];
            let end = (st + BLOCK).min(fs.bitmap.len());
            blk[..end - st].copy_from_slice(&fs.bitmap[st..end]);
            fs.dev.write((s.bstart + i) * SPB, &blk)?;
        }
        fs.put_inode(ROOT_INO, &root).map_err(|e| e.to_string())?;
        fs.commit().map_err(|e| e.to_string())?;
        let mut sbb = vec![0u8; BLOCK];
        sbb[..8].copy_from_slice(MAGIC);
        wr32(&mut sbb, 8, 2);
        for (i, v) in [
            s.blocks, s.jstart, s.jblocks, s.bstart, s.bblocks, s.istart, s.iblocks, s.dstart,
            s.inodes,
        ]
        .iter()
        .enumerate()
        {
            wr64(&mut sbb, 16 + i * 8, *v);
        }
        fs.dev.flush()?;
        fs.dev.write(0, &sbb)?;
        fs.dev.flush()?;
        Ok(fs)
    }

    fn migrate(dev: D) -> Result<Fs<D>, String> {
        let mut old = crate::akfs::Fs::mount(dev)?;
        let (_, used) = old.usage();
        if used > MIGRATE_MAX {
            return Err(format!(
                "this disk has an old akfs v1 filesystem with {} MiB of files, more than the {} MiB that can be migrated in memory; \
                 copy the files off the disk and reformat it (delete the disk image or zero its first sector)",
                used >> 20,
                MIGRATE_MAX >> 20
            ));
        }
        let mut files = Vec::new();
        for (name, _) in old.list("") {
            if let Some(d) = old.read(&name)? {
                files.push((name, d));
            }
        }
        let mut fs = Self::format(old.dev)?;
        for (name, data) in &files {
            fs.write_file(name, data, Cred::ROOT)
                .map_err(|e| format!("migrating {name}: {e}"))?;
        }
        fs.info.migrated = Some(files.len());
        Ok(fs)
    }

    // ------------------------------------------------------------ 块和位图

    fn bit(&self, b: u64) -> bool {
        self.bitmap[(b / 8) as usize] & (1 << (b % 8)) != 0
    }
    fn set_bit(&mut self, b: u64, v: bool) {
        let w = &mut self.bitmap[(b / 8) as usize];
        let was = *w & (1 << (b % 8)) != 0;
        if v {
            *w |= 1 << (b % 8);
        } else {
            *w &= !(1 << (b % 8));
        }
        match (was, v) {
            (false, true) => self.used_bits += 1,
            (true, false) => self.used_bits -= 1,
            _ => {}
        }
    }

    /// 还空着的数据块
    fn free_blocks(&self) -> u64 {
        (self.bitmap.len() as u64 * 8).saturating_sub(self.used_bits)
    }

    fn load_bitmap(&mut self) -> R<()> {
        let mut bm = vec![0u8; self.sb.bblocks as usize * BLOCK];
        self.dev.read(self.sb.bstart * SPB, &mut bm).map_err(io)?;
        bm.truncate((self.sb.blocks as usize).div_ceil(8));
        self.used_bits = bm.iter().map(|b| b.count_ones() as u64).sum();
        self.bitmap = bm;
        Ok(())
    }

    fn alloc_block(&mut self) -> R<u64> {
        let n = self.sb.blocks;
        let start = self.blk_hint.max(self.sb.dstart);
        for k in 0..n - self.sb.dstart {
            let b = self.sb.dstart + (start - self.sb.dstart + k) % (n - self.sb.dstart);
            if !self.bit(b) {
                self.set_bit(b, true);
                self.txn.allocated.push(b);
                self.blk_hint = b + 1;
                return Ok(b);
            }
        }
        Err(FsError::NoSpace)
    }

    fn free_block(&mut self, b: u64) {
        if b >= self.sb.dstart && b < self.sb.blocks {
            self.txn.freed.push(b);
        }
    }

    /// 页缓存里现在有几块
    pub fn page_cache_len(&self) -> usize {
        self.pcache.len()
    }

    /// 读数据块：先看页缓存
    fn data_block(&mut self, b: u64) -> R<Vec<u8>> {
        if let Some(d) = self.pcache.get(&b) {
            self.pc_hits += 1;
            return Ok(d.clone());
        }
        self.pc_misses += 1;
        let d = self.read_raw(b)?;
        self.pc_put(b, d.clone());
        Ok(d)
    }

    fn pc_put(&mut self, b: u64, d: Vec<u8>) {
        if self.page_cache_blocks == 0 {
            return;
        }
        if self.pcache.insert(b, d).is_none() {
            self.pc_order.push_back(b);
            while self.pcache.len() > self.page_cache_blocks {
                match self.pc_order.pop_front() {
                    Some(old) => {
                        self.pcache.remove(&old);
                    }
                    None => break,
                }
            }
        }
    }

    /// 把文件的第 `first`..=`last` 块读进页缓存：缓存里没有的、盘上相邻的块一次读（最多 [`RUN_MAX`] 块）
    fn fetch(&mut self, n: &Inode, first: u64, last: u64) -> R<()> {
        if self.page_cache_blocks == 0 {
            return Ok(());
        }
        let mut run: Vec<u64> = Vec::new();
        for idx in first..=last {
            let b = self.bmap(n, idx)?;
            let missing = b != 0 && !self.pcache.contains_key(&b);
            if !missing || run.last().is_some_and(|l| l + 1 != b) || run.len() >= RUN_MAX {
                self.read_run(&run)?;
                run.clear();
            }
            if missing {
                run.push(b);
            }
        }
        self.read_run(&run)
    }

    fn read_run(&mut self, run: &[u64]) -> R<()> {
        if run.is_empty() {
            return Ok(());
        }
        let mut buf = vec![0u8; run.len() * BLOCK];
        self.dev.read(run[0] * SPB, &mut buf).map_err(io)?;
        self.data_reads += 1;
        for (k, b) in run.iter().enumerate() {
            self.pc_put(*b, buf[k * BLOCK..(k + 1) * BLOCK].to_vec());
        }
        Ok(())
    }

    fn read_raw(&mut self, b: u64) -> R<Vec<u8>> {
        let mut v = vec![0u8; BLOCK];
        self.dev.read(b * SPB, &mut v).map_err(io)?;
        Ok(v)
    }

    /// 读元数据块：事务里改过的优先，然后是缓存，最后读盘。
    fn meta(&mut self, b: u64) -> R<Vec<u8>> {
        if let Some(d) = self.txn.dirty.get(&b) {
            return Ok(d.clone());
        }
        if let Some(d) = self.cache.get(&b) {
            return Ok(d.clone());
        }
        let d = self.read_raw(b)?;
        if self.cache.len() > 512 {
            self.cache.pop_first();
        }
        self.cache.insert(b, d.clone());
        Ok(d)
    }

    fn set_meta(&mut self, b: u64, d: Vec<u8>) {
        self.txn.dirty.insert(b, d);
    }

    // ------------------------------------------------------------ 事务

    fn abort(&mut self) {
        for b in core::mem::take(&mut self.txn.allocated) {
            self.set_bit(b, false);
        }
        self.txn.freed.clear();
        self.txn.dirty.clear();
    }

    fn commit(&mut self) -> R<()> {
        // 位图：分配的位已经在内存里置上了，释放的现在清掉；涉及到的位图块进事务
        let freed = core::mem::take(&mut self.txn.freed);
        for b in &freed {
            self.set_bit(*b, false);
        }
        let mut touched: BTreeSet<u64> = BTreeSet::new();
        for b in self.txn.allocated.iter().chain(freed.iter()) {
            touched.insert(b / (BLOCK as u64 * 8));
        }
        for i in touched {
            let st = i as usize * BLOCK;
            let end = (st + BLOCK).min(self.bitmap.len());
            let mut blk = vec![0u8; BLOCK];
            blk[..end - st].copy_from_slice(&self.bitmap[st..end]);
            self.txn.dirty.insert(self.sb.bstart + i, blk);
        }
        if self.txn.dirty.len() > JMAX || self.txn.dirty.len() as u64 >= self.sb.jblocks {
            // 日志放不下：释放的块恢复成占用，分配的由 abort 撤销
            for b in &freed {
                self.set_bit(*b, true);
            }
            return Err(FsError::TooBig);
        }
        let dirty = core::mem::take(&mut self.txn.dirty);
        self.txn.allocated.clear();
        if dirty.is_empty() {
            return Ok(());
        }
        self.write_journal(&dirty)?;
        for (b, d) in dirty {
            if self.cache.len() > 512 {
                self.cache.pop_first();
            }
            self.cache.insert(b, d);
        }
        Ok(())
    }

    fn write_journal(&mut self, dirty: &BTreeMap<u64, Vec<u8>>) -> R<()> {
        let j = self.sb.jstart;
        let mut payload = Vec::with_capacity(dirty.len() * BLOCK);
        let mut hdr = vec![0u8; BLOCK];
        hdr[..8].copy_from_slice(JMAGIC);
        wr32(&mut hdr, 16, dirty.len() as u32);
        let mut h = FNV0;
        for (i, (b, d)) in dirty.iter().enumerate() {
            wr64(&mut hdr, 32 + i * 8, *b);
            payload.extend_from_slice(d);
            h = fnv(h, d);
        }
        h = fnv(h, &hdr[16..]);
        wr64(&mut hdr, 8, h);
        self.dev.write((j + 1) * SPB, &payload).map_err(io)?;
        self.dev.flush().map_err(io)?;
        // 提交点
        self.dev.write(j * SPB, &hdr).map_err(io)?;
        self.dev.flush().map_err(io)?;
        // 检查点：写回原位
        for (b, d) in dirty {
            self.dev.write(b * SPB, d).map_err(io)?;
        }
        self.dev.flush().map_err(io)?;
        self.dev.write(j * SPB, &[0u8; BLOCK]).map_err(io)?;
        Ok(())
    }

    /// 挂载时：日志头有效就把载荷写回原位。返回是否重放了。
    fn replay(&mut self) -> R<bool> {
        let j = self.sb.jstart;
        let hdr = self.read_raw(j)?;
        if &hdr[..8] != JMAGIC {
            return Ok(false);
        }
        let n = rd32(&hdr, 16) as usize;
        if n == 0 || n > JMAX || n as u64 >= self.sb.jblocks {
            return Ok(false);
        }
        let mut payload = vec![0u8; n * BLOCK];
        self.dev.read((j + 1) * SPB, &mut payload).map_err(io)?;
        let mut h = FNV0;
        for i in 0..n {
            h = fnv(h, &payload[i * BLOCK..(i + 1) * BLOCK]);
        }
        h = fnv(h, &hdr[16..]);
        if h != rd64(&hdr, 8) {
            // 写了一半的日志：事务没有提交，丢掉
            self.dev.write(j * SPB, &[0u8; BLOCK]).map_err(io)?;
            return Ok(false);
        }
        for i in 0..n {
            let b = rd64(&hdr, 32 + i * 8);
            if b == 0 || b >= self.sb.dstart.max(self.sb.blocks) {
                return Err(FsError::Corrupt(format!("journal names block {b}")));
            }
            self.dev
                .write(b * SPB, &payload[i * BLOCK..(i + 1) * BLOCK])
                .map_err(io)?;
        }
        self.dev.flush().map_err(io)?;
        self.dev.write(j * SPB, &[0u8; BLOCK]).map_err(io)?;
        self.dev.flush().map_err(io)?;
        Ok(true)
    }

    /// 执行一个操作：成功就提交，出错就撤销。
    fn op<T>(&mut self, f: impl FnOnce(&mut Self) -> R<T>) -> R<T> {
        match f(self) {
            Ok(v) => match self.commit() {
                Ok(()) => Ok(v),
                Err(e) => {
                    self.abort();
                    Err(e)
                }
            },
            Err(e) => {
                self.abort();
                Err(e)
            }
        }
    }

    // ------------------------------------------------------------ inode

    fn get_inode(&mut self, ino: u32) -> R<Inode> {
        if ino == 0 || ino as u64 > self.sb.inodes {
            return Err(FsError::Corrupt(format!("bad inode number {ino}")));
        }
        let i = ino as u64 - 1;
        let blk = self.meta(self.sb.istart + i / IPB)?;
        let o = (i % IPB) as usize * INODE;
        Ok(Inode::decode(&blk[o..o + INODE]))
    }

    fn put_inode(&mut self, ino: u32, n: &Inode) -> R<()> {
        let i = ino as u64 - 1;
        let b = self.sb.istart + i / IPB;
        let mut blk = self.meta(b)?;
        let o = (i % IPB) as usize * INODE;
        n.encode(&mut blk[o..o + INODE]);
        self.set_meta(b, blk);
        Ok(())
    }

    fn alloc_inode(&mut self) -> R<u32> {
        let n = self.sb.inodes;
        for k in 0..n {
            let ino = ((self.ino_hint - 1 + k) % n) + 1;
            if self.get_inode(ino as u32)?.mode == 0 {
                self.ino_hint = ino + 1;
                return Ok(ino as u32);
            }
        }
        Err(FsError::NoSpace)
    }

    // ------------------------------------------------------------ 块映射

    fn bmap(&mut self, n: &Inode, idx: u64) -> R<u64> {
        if idx < NDIRECT {
            return Ok(n.direct[idx as usize] as u64);
        }
        let idx = idx - NDIRECT;
        if idx < PPB {
            if n.ind == 0 {
                return Ok(0);
            }
            let b = self.meta(n.ind as u64)?;
            return Ok(rd32(&b, idx as usize * 4) as u64);
        }
        let idx = idx - PPB;
        if idx >= PPB * PPB || n.dind == 0 {
            return Ok(0);
        }
        let l1 = self.meta(n.dind as u64)?;
        let p = rd32(&l1, (idx / PPB) as usize * 4) as u64;
        if p == 0 {
            return Ok(0);
        }
        let l2 = self.meta(p)?;
        Ok(rd32(&l2, (idx % PPB) as usize * 4) as u64)
    }

    /// 间接块里第 `slot` 项改成 `v`；间接块不存在时（`*blk == 0`）新建一个。
    fn set_slot(&mut self, blk: &mut u32, slot: u64, v: u32) -> R<()> {
        let mut d = if *blk == 0 {
            if v == 0 {
                return Ok(());
            }
            *blk = self.alloc_block()? as u32;
            vec![0u8; BLOCK]
        } else {
            self.meta(*blk as u64)?
        };
        wr32(&mut d, slot as usize * 4, v);
        self.set_meta(*blk as u64, d);
        Ok(())
    }

    fn set_bmap(&mut self, n: &mut Inode, idx: u64, v: u32) -> R<()> {
        if idx < NDIRECT {
            n.direct[idx as usize] = v;
            return Ok(());
        }
        let idx = idx - NDIRECT;
        if idx < PPB {
            let mut ind = n.ind;
            self.set_slot(&mut ind, idx, v)?;
            n.ind = ind;
            return Ok(());
        }
        let idx = idx - PPB;
        if idx >= PPB * PPB {
            return Err(FsError::TooBig);
        }
        let mut dind = n.dind;
        let mut p = if dind == 0 {
            0
        } else {
            rd32(&self.meta(dind as u64)?, (idx / PPB) as usize * 4)
        };
        let had = p;
        self.set_slot(&mut p, idx % PPB, v)?;
        if p != had {
            self.set_slot(&mut dind, idx / PPB, p)?;
        }
        n.dind = dind;
        Ok(())
    }

    /// 把文件截到 `size`：释放后面的数据块；截断点在块中间时把这一块的尾部清零（写时复制一块新的）。
    fn truncate(&mut self, n: &mut Inode, size: u64) -> R<()> {
        if size >= n.size {
            n.size = size;
            return Ok(());
        }
        let keep = size.div_ceil(BLOCK as u64);
        let have = n.size.div_ceil(BLOCK as u64);
        for idx in keep..have {
            let b = self.bmap(n, idx)?;
            if b != 0 {
                self.free_block(b);
                self.set_bmap(n, idx, 0)?;
            }
        }
        // 间接块整块不用了就释放
        if keep <= NDIRECT && n.ind != 0 {
            self.free_block(n.ind as u64);
            n.ind = 0;
        }
        if keep <= NDIRECT + PPB && n.dind != 0 {
            let l1 = self.meta(n.dind as u64)?;
            for i in 0..PPB as usize {
                let p = rd32(&l1, i * 4);
                if p != 0 {
                    self.free_block(p as u64);
                }
            }
            self.free_block(n.dind as u64);
            n.dind = 0;
        }
        if size % BLOCK as u64 != 0 {
            let idx = size / BLOCK as u64;
            let old = self.bmap(n, idx)?;
            if old != 0 {
                let mut d = self.data_block(old)?;
                d[(size % BLOCK as u64) as usize..].fill(0);
                let nb = self.alloc_block()?;
                self.dev.write(nb * SPB, &d).map_err(io)?;
                self.pc_put(nb, d);
                self.set_bmap(n, idx, nb as u32)?;
                self.free_block(old);
            }
        }
        n.size = size;
        Ok(())
    }

    /// 写数据（写时复制：每个碰到的块都换成新块）。
    fn write_data(&mut self, n: &mut Inode, off: u64, data: &[u8]) -> R<()> {
        let end = off.checked_add(data.len() as u64).ok_or(FsError::TooBig)?;
        if end > (NDIRECT + PPB + PPB * PPB) * BLOCK as u64 {
            return Err(FsError::TooBig);
        }
        let mut pos = off;
        while pos < end {
            let idx = pos / BLOCK as u64;
            let bo = (pos % BLOCK as u64) as usize;
            let take = (BLOCK - bo).min((end - pos) as usize);
            let old = self.bmap(n, idx)?;
            let mut blk = if take == BLOCK {
                vec![0u8; BLOCK]
            } else if old != 0 {
                self.data_block(old)?
            } else {
                vec![0u8; BLOCK]
            };
            let src = (pos - off) as usize;
            blk[bo..bo + take].copy_from_slice(&data[src..src + take]);
            let nb = self.alloc_block()?;
            self.dev.write(nb * SPB, &blk).map_err(io)?;
            self.pc_put(nb, blk);
            self.set_bmap(n, idx, nb as u32)?;
            if old != 0 {
                self.free_block(old);
            }
            pos += take as u64;
        }
        n.size = n.size.max(end);
        Ok(())
    }

    fn read_data(&mut self, n: &Inode, off: u64, len: usize) -> R<Vec<u8>> {
        if off >= n.size {
            return Ok(Vec::new());
        }
        let end = (off + len as u64).min(n.size);
        let mut out = Vec::with_capacity((end - off) as usize);
        let mut pos = off;
        while pos < end {
            let idx = pos / BLOCK as u64;
            let bo = (pos % BLOCK as u64) as usize;
            let take = (BLOCK - bo).min((end - pos) as usize);
            let b = self.bmap(n, idx)?;
            if b == 0 {
                out.extend(core::iter::repeat_n(0u8, take));
            } else {
                let d = self.data_block(b)?;
                out.extend_from_slice(&d[bo..bo + take]);
            }
            pos += take as u64;
        }
        Ok(out)
    }

    // ------------------------------------------------------------ 目录

    fn dir_entries(&mut self, n: &Inode) -> R<Vec<DirEntry>> {
        let raw = self.read_data(n, 0, n.size as usize)?;
        let mut v = Vec::new();
        let mut o = 0;
        while o + 6 <= raw.len() {
            let ino = rd32(&raw, o);
            // 类型：1 文件、2 目录、3 符号链接
            let dir = raw[o + 4] == 2;
            let l = raw[o + 5] as usize;
            if o + 6 + l > raw.len() {
                return Err(FsError::Corrupt("truncated directory entry".into()));
            }
            v.push(DirEntry {
                name: String::from_utf8_lossy(&raw[o + 6..o + 6 + l]).into_owned(),
                ino,
                dir,
                link: raw[o + 4] == 3,
            });
            o += 6 + l;
        }
        Ok(v)
    }

    fn put_dir(&mut self, ino: u32, n: &mut Inode, ents: &[DirEntry]) -> R<()> {
        let mut raw = Vec::new();
        for e in ents {
            raw.extend_from_slice(&e.ino.to_le_bytes());
            raw.push(if e.dir {
                2
            } else if e.link {
                3
            } else {
                1
            });
            raw.push(e.name.len() as u8);
            raw.extend_from_slice(e.name.as_bytes());
        }
        self.truncate(n, 0)?;
        self.write_data(n, 0, &raw)?;
        n.mtime = self.now;
        n.ctime = self.now;
        self.put_inode(ino, n)
    }

    // ------------------------------------------------------------ 路径和权限

    fn may(&self, n: &Inode, c: Cred, want: u32) -> bool {
        if c.uid == 0 {
            return true;
        }
        let bits = if c.uid == n.uid {
            (n.mode >> 6) & 7
        } else if c.gid == n.gid {
            (n.mode >> 3) & 7
        } else {
            n.mode & 7
        };
        bits & want == want
    }

    fn split(path: &str) -> R<Vec<&str>> {
        if !path.starts_with('/') {
            return Err(FsError::Inval(format!("{path}: path must be absolute")));
        }
        let mut v = Vec::new();
        for c in path.split('/') {
            match c {
                "" | "." => {}
                ".." => return Err(FsError::Inval(format!("{path}: '..' is not allowed"))),
                c if c.len() > MAX_NAME => return Err(FsError::NameTooLong),
                c => v.push(c),
            }
        }
        Ok(v)
    }

    /// 找到路径对应的 inode；每一级目录都要有搜索（x）权限。
    fn walk(&mut self, parts: &[&str], c: Cred) -> R<(u32, Inode)> {
        let mut ino = ROOT_INO;
        let mut n = self.get_inode(ino)?;
        for p in parts {
            if !n.is_dir() {
                return Err(FsError::NotDir);
            }
            if !self.may(&n, c, 1) {
                return Err(FsError::Access);
            }
            let e = self
                .dir_entries(&n)?
                .into_iter()
                .find(|e| e.name == *p)
                .ok_or(FsError::NotFound)?;
            ino = e.ino;
            n = self.get_inode(ino)?;
            if n.mode == 0 {
                return Err(FsError::Corrupt(format!(
                    "directory entry {p} points to a free inode"
                )));
            }
        }
        Ok((ino, n))
    }

    /// 在目录 `dino` 下新建一项（文件或目录），属主是 `c`。
    fn create_in(
        &mut self,
        dino: u32,
        dn: &mut Inode,
        name: &str,
        mode: u32,
        c: Cred,
    ) -> R<(u32, Inode)> {
        if !dn.is_dir() {
            return Err(FsError::NotDir);
        }
        if !self.may(dn, c, 3) {
            return Err(FsError::Access);
        }
        if name.is_empty() || name.contains('/') || name.contains('\0') {
            return Err(FsError::Inval(format!("bad file name {name:?}")));
        }
        let mut ents = self.dir_entries(dn)?;
        if ents.iter().any(|e| e.name == name) {
            return Err(FsError::Exists);
        }
        let ino = self.alloc_inode()?;
        let dir = mode & S_IFMT == S_IFDIR;
        let n = Inode {
            mode,
            nlink: if dir { 2 } else { 1 },
            uid: c.uid,
            gid: c.gid,
            mtime: self.now,
            ctime: self.now,
            ..Inode::default()
        };
        self.put_inode(ino, &n)?;
        ents.push(DirEntry {
            name: name.to_string(),
            ino,
            dir,
            link: mode & S_IFMT == S_IFLNK,
        });
        self.put_dir(dino, dn, &ents)?;
        Ok((ino, n))
    }

    /// 逐级找父目录，`parents` 时缺的目录按 0755 建出来。
    fn parent(&mut self, parts: &[&str], c: Cred, parents: bool) -> R<(u32, Inode)> {
        let mut ino = ROOT_INO;
        let mut n = self.get_inode(ino)?;
        for p in &parts[..parts.len() - 1] {
            if !n.is_dir() {
                return Err(FsError::NotDir);
            }
            if !self.may(&n, c, 1) {
                return Err(FsError::Access);
            }
            match self.dir_entries(&n)?.into_iter().find(|e| e.name == *p) {
                Some(e) => {
                    ino = e.ino;
                    n = self.get_inode(ino)?;
                }
                None if parents => {
                    let (i, m) = self.create_in(ino, &mut n, p, S_IFDIR | 0o755, c)?;
                    ino = i;
                    n = m;
                }
                None => return Err(FsError::NotFound),
            }
        }
        if !n.is_dir() {
            return Err(FsError::NotDir);
        }
        Ok((ino, n))
    }

    fn stat_of(ino: u32, n: &Inode) -> Stat {
        Stat {
            ino,
            mode: n.mode,
            uid: n.uid,
            gid: n.gid,
            nlink: n.nlink,
            size: n.size,
            mtime: n.mtime,
            atime: if n.atime == 0 { n.mtime } else { n.atime },
            ctime: if n.ctime == 0 { n.mtime } else { n.ctime },
        }
    }

    /// 读过以后按访问时间的规则（[`Fs::atime`]）更新 atime：relatime 时只在 atime 不比 mtime / ctime 新、
    /// 或者已经是一天以前的时候写（和 Linux 的默认挂载选项一样，所以反复读同一个文件不会每次都写盘）。
    /// 更新是一个只改 inode 的小事务；失败（盘满了、只读）时不影响读。
    fn touch_atime(&mut self, ino: u32, n: &Inode) {
        let now = self.now;
        let due = match self.atime {
            ATIME_NONE => false,
            ATIME_STRICT => now > n.atime,
            _ => {
                now > n.atime
                    && (n.atime <= n.mtime || n.atime <= n.ctime || now - n.atime >= 86_400)
            }
        };
        if due {
            self.atime_updates += 1;
            let _ = self.op(|fs| {
                let mut m = fs.get_inode(ino)?;
                m.atime = now;
                fs.put_inode(ino, &m)
            });
        }
    }

    // ------------------------------------------------------------ 对外接口（带身份）

    pub fn stat(&mut self, path: &str, c: Cred) -> R<Stat> {
        let parts = Self::split(path)?;
        let (ino, n) = self.walk(&parts, c)?;
        let mut st = Self::stat_of(ino, &n);
        // 还没写回的写：长度和修改时间按内存里的
        if let Some(d) = self.dirty.get(&ino) {
            st.size = d.size;
            st.mtime = d.mtime;
            st.ctime = d.mtime;
        }
        Ok(st)
    }

    pub fn read_at(&mut self, path: &str, off: u64, len: usize, c: Cred) -> R<Vec<u8>> {
        let parts = Self::split(path)?;
        let (ino, n) = self.walk(&parts, c)?;
        if n.is_dir() {
            return Err(FsError::IsDir);
        }
        if !self.may(&n, c, 4) {
            return Err(FsError::Access);
        }
        let d = self.read_file_data(ino, &n, off, len)?;
        // relatime 比的是现在的修改时间（还没写回的写也算）
        let mut eff = n.clone();
        if let Some(dd) = self.dirty.get(&ino) {
            eff.mtime = dd.mtime;
            eff.ctime = dd.mtime;
        }
        self.touch_atime(ino, &eff);
        Ok(d)
    }

    /// 改访问时间和修改时间（utimensat；None 是不改）。设成任意时间要是属主或者 root；都设成现在
    /// （`now_only`，UTIME_NOW / 参数是 NULL）时有写权限也行。ctime 变成现在。
    pub fn set_times(
        &mut self,
        path: &str,
        atime: Option<u64>,
        mtime: Option<u64>,
        now_only: bool,
        c: Cred,
    ) -> R<()> {
        let parts = Self::split(path)?;
        self.settle(&parts, false)?;
        self.op(|fs| {
            let (ino, mut n) = fs.walk(&parts, c)?;
            let owner = c.uid == 0 || c.uid == n.uid;
            if !owner && !(now_only && fs.may(&n, c, 2)) {
                return Err(if now_only {
                    FsError::Access
                } else {
                    FsError::Perm
                });
            }
            if let Some(a) = atime {
                n.atime = a;
            }
            if let Some(m) = mtime {
                n.mtime = m;
            }
            n.ctime = fs.now;
            fs.put_inode(ino, &n)
        })
    }

    /// 读整个文件。
    pub fn read_file(&mut self, path: &str, c: Cred) -> R<Vec<u8>> {
        self.read_at(path, 0, usize::MAX >> 1, c)
    }

    /// 按偏移写；`flags` 取 [`O_CREATE`] / [`O_TRUNC`] / [`O_APPEND`]。新文件的权限是 `mode`（0644 之类）。
    /// 开着回写（[`Fs::writeback`]，默认）时数据先进内存（建文件、截断照样马上是一个事务），见 [`Dirty`]。
    pub fn write_at(
        &mut self,
        path: &str,
        off: u64,
        data: &[u8],
        flags: u32,
        mode: u32,
        c: Cred,
    ) -> R<usize> {
        if !self.writeback {
            return self.write_at_sync(path, off, data, flags, mode, c);
        }
        let parts = Self::split(path)?;
        if parts.is_empty() {
            return Err(FsError::IsDir);
        }
        let ino = match self.walk(&parts, c) {
            Ok((ino, n)) => {
                if n.is_dir() {
                    return Err(FsError::IsDir);
                }
                if !self.may(&n, c, 2) {
                    return Err(FsError::Access);
                }
                if flags & O_TRUNC != 0 {
                    // 截断：没写回的数据一起扔掉
                    self.discard(ino);
                    self.op(|fs| {
                        let mut n = fs.get_inode(ino)?;
                        fs.truncate(&mut n, 0)?;
                        n.mtime = fs.now;
                        n.ctime = fs.now;
                        fs.put_inode(ino, &n)
                    })?;
                }
                ino
            }
            Err(FsError::NotFound) if flags & O_CREATE != 0 => {
                // 新文件：建 inode 和目录项是一个事务，数据再进回写缓存
                let ino = self.op(|fs| {
                    let (pino, mut pn) = fs.parent(&parts, c, false)?;
                    if !fs.may(&pn, c, 1) {
                        return Err(FsError::Access);
                    }
                    let name = parts[parts.len() - 1];
                    fs.create_in(pino, &mut pn, name, S_IFREG | (mode & 0o7777), c)
                        .map(|(i, _)| i)
                })?;
                ino
            }
            Err(e) => return Err(e),
        };
        self.buffer_write(ino, off, data, flags & O_APPEND != 0)?;
        Ok(data.len())
    }

    /// 不经过回写缓存的 `write_at`（一次写一个事务）
    fn write_at_sync(
        &mut self,
        path: &str,
        off: u64,
        data: &[u8],
        flags: u32,
        mode: u32,
        c: Cred,
    ) -> R<usize> {
        let parts = Self::split(path)?;
        if parts.is_empty() {
            return Err(FsError::IsDir);
        }
        self.op(|fs| {
            let (pino, mut pn) = fs.parent(&parts, c, false)?;
            let name = parts[parts.len() - 1];
            let found = fs.dir_entries(&pn)?.into_iter().find(|e| e.name == name);
            let (ino, mut n) = match found {
                Some(e) => {
                    let n = fs.get_inode(e.ino)?;
                    if n.is_dir() {
                        return Err(FsError::IsDir);
                    }
                    if !fs.may(&n, c, 2) {
                        return Err(FsError::Access);
                    }
                    (e.ino, n)
                }
                None if flags & O_CREATE != 0 => {
                    if !fs.may(&pn, c, 1) {
                        return Err(FsError::Access);
                    }
                    fs.create_in(pino, &mut pn, name, S_IFREG | (mode & 0o7777), c)?
                }
                None => return Err(FsError::NotFound),
            };
            if flags & O_TRUNC != 0 {
                fs.truncate(&mut n, 0)?;
            }
            let at = if flags & O_APPEND != 0 { n.size } else { off };
            fs.write_data(&mut n, at, data)?;
            n.mtime = fs.now;
            n.ctime = fs.now;
            fs.put_inode(ino, &n)?;
            Ok(data.len())
        })
    }

    /// 整个文件替换成 `data`；上级目录不存在时建出来（agent 的 file! 工具用，和 v1 的平铺路径兼容）。
    /// 不经过回写缓存：整个替换是一个事务（崩溃以后是旧内容或者新内容），这个文件没写回的数据扔掉。
    pub fn write_file(&mut self, path: &str, data: &[u8], c: Cred) -> R<()> {
        let parts = Self::split(path)?;
        if parts.is_empty() {
            return Err(FsError::IsDir);
        }
        if !self.dirty.is_empty() {
            if let Ok((ino, n)) = self.walk(&parts, c) {
                if !n.is_dir() && self.may(&n, c, 2) {
                    self.discard(ino);
                }
            }
        }
        self.op(|fs| {
            let (pino, mut pn) = fs.parent(&parts, c, true)?;
            let name = parts[parts.len() - 1];
            let found = fs.dir_entries(&pn)?.into_iter().find(|e| e.name == name);
            let (ino, mut n) = match found {
                Some(e) => {
                    let n = fs.get_inode(e.ino)?;
                    if n.is_dir() {
                        return Err(FsError::IsDir);
                    }
                    if !fs.may(&n, c, 2) {
                        return Err(FsError::Access);
                    }
                    (e.ino, n)
                }
                None => fs.create_in(pino, &mut pn, name, S_IFREG | 0o644, c)?,
            };
            fs.truncate(&mut n, 0)?;
            fs.write_data(&mut n, 0, data)?;
            n.mtime = fs.now;
            n.ctime = fs.now;
            fs.put_inode(ino, &n)
        })
    }

    pub fn mkdir(&mut self, path: &str, mode: u32, c: Cred, parents: bool) -> R<()> {
        let parts = Self::split(path)?;
        if parts.is_empty() {
            return Err(FsError::Exists);
        }
        self.op(|fs| {
            let (pino, mut pn) = fs.parent(&parts, c, parents)?;
            let name = parts[parts.len() - 1];
            if parents {
                if let Some(e) = fs.dir_entries(&pn)?.into_iter().find(|e| e.name == name) {
                    return if e.dir { Ok(()) } else { Err(FsError::Exists) };
                }
            }
            fs.create_in(pino, &mut pn, name, S_IFDIR | (mode & 0o7777), c)?;
            Ok(())
        })
    }

    /// 删除文件或空目录（要对上级目录有写和搜索权限）。
    pub fn remove(&mut self, path: &str, c: Cred) -> R<()> {
        let parts = Self::split(path)?;
        if parts.is_empty() {
            return Err(FsError::Perm);
        }
        self.settle(&parts, true)?;
        self.op(|fs| {
            let (pino, mut pn) = fs.parent(&parts, c, false)?;
            if !fs.may(&pn, c, 3) {
                return Err(FsError::Access);
            }
            let name = parts[parts.len() - 1];
            let mut ents = fs.dir_entries(&pn)?;
            let i = ents
                .iter()
                .position(|e| e.name == name)
                .ok_or(FsError::NotFound)?;
            let ino = ents[i].ino;
            let mut n = fs.get_inode(ino)?;
            if n.is_dir() && !fs.dir_entries(&n)?.is_empty() {
                return Err(FsError::NotEmpty);
            }
            fs.drop_link(ino, &mut n)?;
            ents.remove(i);
            fs.put_dir(pino, &mut pn, &ents)
        })
    }

    /// 去掉 inode 的一个名字：硬链接还有别的名字时只减链接数，最后一个名字去掉时释放数据和 inode
    fn drop_link(&mut self, ino: u32, n: &mut Inode) -> R<()> {
        if !n.is_dir() && n.nlink > 1 {
            n.nlink -= 1;
            n.ctime = self.now;
            return self.put_inode(ino, n);
        }
        self.truncate(n, 0)?;
        self.put_inode(ino, &Inode::default())
    }

    /// 硬链接：`new` 是 `old` 这个文件的另一个名字（目录不能硬链接）；要对 `new` 的上级目录有写和搜索权限
    pub fn link(&mut self, old: &str, new: &str, c: Cred) -> R<()> {
        let op = Self::split(old)?;
        let np = Self::split(new)?;
        if np.is_empty() {
            return Err(FsError::Exists);
        }
        self.op(|fs| {
            let (ino, mut n) = fs.walk(&op, c)?;
            if n.is_dir() {
                return Err(FsError::Perm);
            }
            let (dino, mut dn) = fs.parent(&np, c, false)?;
            if !fs.may(&dn, c, 3) {
                return Err(FsError::Access);
            }
            let name = np[np.len() - 1];
            let mut ents = fs.dir_entries(&dn)?;
            if ents.iter().any(|e| e.name == name) {
                return Err(FsError::Exists);
            }
            n.nlink += 1;
            n.ctime = fs.now;
            fs.put_inode(ino, &n)?;
            ents.push(DirEntry {
                name: name.to_string(),
                ino,
                dir: false,
                link: n.mode & S_IFMT == S_IFLNK,
            });
            fs.put_dir(dino, &mut dn, &ents)
        })
    }

    /// 符号链接：在 `path` 建一个内容是 `target` 的符号链接（属主是 `c`，权限 0777）
    pub fn symlink(&mut self, target: &str, path: &str, c: Cred) -> R<()> {
        let parts = Self::split(path)?;
        if parts.is_empty() {
            return Err(FsError::Exists);
        }
        if target.is_empty() || target.len() > MAX_LINK || target.contains('\0') {
            return Err(FsError::Inval(format!(
                "bad symbolic link target {target:?}"
            )));
        }
        self.op(|fs| {
            let (dino, mut dn) = fs.parent(&parts, c, false)?;
            let (ino, mut n) =
                fs.create_in(dino, &mut dn, parts[parts.len() - 1], S_IFLNK | 0o777, c)?;
            fs.write_data(&mut n, 0, target.as_bytes())?;
            fs.put_inode(ino, &n)
        })
    }

    /// 建一个特殊文件（现在只有 socket 文件，S_IFSOCK）：没有内容，属主是 `c`
    pub fn mknod(&mut self, path: &str, mode: u32, c: Cred) -> R<()> {
        let parts = Self::split(path)?;
        if parts.is_empty() {
            return Err(FsError::Exists);
        }
        if mode & S_IFMT != S_IFSOCK {
            return Err(FsError::Perm);
        }
        self.op(|fs| {
            let (dino, mut dn) = fs.parent(&parts, c, false)?;
            fs.create_in(
                dino,
                &mut dn,
                parts[parts.len() - 1],
                mode & (S_IFMT | 0o7777),
                c,
            )?;
            Ok(())
        })
    }

    /// 读符号链接的目标；不是符号链接时 Inval
    pub fn readlink(&mut self, path: &str, c: Cred) -> R<String> {
        let parts = Self::split(path)?;
        let (_, n) = self.walk(&parts, c)?;
        if n.mode & S_IFMT != S_IFLNK {
            return Err(FsError::Inval(format!("{path}: not a symbolic link")));
        }
        let raw = self.read_data(&n, 0, n.size as usize)?;
        Ok(String::from_utf8_lossy(&raw).into_owned())
    }

    /// 改名（同一个文件系统里，原子的）：`new` 已经存在时被替换（文件换文件；目录只能换空目录）；
    /// 目录不能搬进它自己下面；两边的上级目录都要有写和搜索权限
    pub fn rename(&mut self, old: &str, new: &str, c: Cred) -> R<()> {
        let op = Self::split(old)?;
        let np = Self::split(new)?;
        if op.is_empty() || np.is_empty() {
            return Err(FsError::Perm);
        }
        if op == np {
            return self.stat(old, c).map(|_| ());
        }
        if np.len() > op.len() && np[..op.len()] == op[..] {
            return Err(FsError::Inval(format!(
                "cannot move {old} into its own subdirectory {new}"
            )));
        }
        // 改名之前先把要搬的文件写回（“写临时文件、改名盖掉旧文件”以后崩溃也不会是空文件），
        // 被盖掉的文件没写回的数据扔掉
        self.settle(&op, false)?;
        self.settle(&np, true)?;
        self.op(|fs| {
            let (sino, mut sn) = fs.parent(&op, c, false)?;
            let (dino, mut dn) = fs.parent(&np, c, false)?;
            if !fs.may(&sn, c, 3) || !fs.may(&dn, c, 3) {
                return Err(FsError::Access);
            }
            let (sname, dname) = (op[op.len() - 1], np[np.len() - 1]);
            let mut sents = fs.dir_entries(&sn)?;
            let si = sents
                .iter()
                .position(|e| e.name == sname)
                .ok_or(FsError::NotFound)?;
            let moving = sents[si].clone();
            // 目标已经存在：先把它去掉（同一个 inode 的两个名字之间改名什么也不做）
            let mut dents = if dino == sino {
                sents.clone()
            } else {
                fs.dir_entries(&dn)?
            };
            if let Some(di) = dents.iter().position(|e| e.name == dname) {
                let victim = dents[di].clone();
                if victim.ino == moving.ino {
                    return Ok(());
                }
                let mut vn = fs.get_inode(victim.ino)?;
                match (moving.dir, vn.is_dir()) {
                    (false, true) => return Err(FsError::IsDir),
                    (true, false) => return Err(FsError::NotDir),
                    (true, true) if !fs.dir_entries(&vn)?.is_empty() => {
                        return Err(FsError::NotEmpty)
                    }
                    _ => {}
                }
                fs.drop_link(victim.ino, &mut vn)?;
                dents.remove(di);
            }
            let entry = DirEntry {
                name: dname.to_string(),
                ..moving
            };
            if dino == sino {
                dents.retain(|e| e.name != sname);
                dents.push(entry);
                fs.put_dir(dino, &mut dn, &dents)
            } else {
                sents.remove(si);
                fs.put_dir(sino, &mut sn, &sents)?;
                dents.push(entry);
                // 上级目录的 inode 可能被上面的写改过：重新读
                let mut dn = fs.get_inode(dino)?;
                fs.put_dir(dino, &mut dn, &dents)
            }
        })
    }

    pub fn readdir(&mut self, path: &str, c: Cred) -> R<Vec<DirEntry>> {
        let parts = Self::split(path)?;
        let (ino, n) = self.walk(&parts, c)?;
        if !n.is_dir() {
            return Err(FsError::NotDir);
        }
        if !self.may(&n, c, 4) {
            return Err(FsError::Access);
        }
        let mut v = self.dir_entries(&n)?;
        v.sort_by(|a, b| a.name.cmp(&b.name));
        self.touch_atime(ino, &n);
        Ok(v)
    }

    /// 改权限位：只有属主和 root 可以。
    pub fn chmod(&mut self, path: &str, mode: u32, c: Cred) -> R<()> {
        let parts = Self::split(path)?;
        self.op(|fs| {
            let (ino, mut n) = fs.walk(&parts, c)?;
            if c.uid != 0 && c.uid != n.uid {
                return Err(FsError::Perm);
            }
            n.mode = (n.mode & S_IFMT) | (mode & 0o7777);
            n.ctime = fs.now;
            fs.put_inode(ino, &n)
        })
    }

    /// 改属主：只有 root 可以。
    pub fn chown(&mut self, path: &str, uid: u32, gid: u32, c: Cred) -> R<()> {
        let parts = Self::split(path)?;
        self.op(|fs| {
            let (ino, mut n) = fs.walk(&parts, c)?;
            if c.uid != 0 {
                return Err(FsError::Perm);
            }
            n.uid = uid;
            n.gid = gid;
            n.ctime = fs.now;
            fs.put_inode(ino, &n)
        })
    }

    /// 递归列出 `dir` 下所有文件：(完整路径, 大小)，按路径排序。
    pub fn walk_files(&mut self, dir: &str) -> R<Vec<(String, u64)>> {
        let mut out = Vec::new();
        let parts = Self::split(dir)?;
        let (_, n) = match self.walk(&parts, Cred::ROOT) {
            Ok(x) => x,
            Err(FsError::NotFound) | Err(FsError::NotDir) => return Ok(out),
            Err(e) => return Err(e),
        };
        let base = if parts.is_empty() {
            String::new()
        } else {
            format!("/{}", parts.join("/"))
        };
        let mut stack = vec![(base, n)];
        while let Some((p, n)) = stack.pop() {
            for e in self.dir_entries(&n)? {
                let child = self.get_inode(e.ino)?;
                let cp = format!("{p}/{}", e.name);
                if child.is_dir() {
                    stack.push((cp, child));
                } else {
                    let size = self.dirty.get(&e.ino).map_or(child.size, |d| d.size);
                    out.push((cp, size));
                }
            }
        }
        out.sort();
        Ok(out)
    }

    /// 删掉整棵目录树（root 身份，控制面回收 local PV 时用），返回删了几个文件。
    pub fn remove_tree(&mut self, dir: &str) -> R<usize> {
        let files = self.walk_files(dir)?;
        for (f, _) in &files {
            self.remove(f, Cred::ROOT)?;
        }
        // 再从深到浅删目录
        let mut dirs = Vec::new();
        let parts = Self::split(dir)?;
        if let Ok((_, n)) = self.walk(&parts, Cred::ROOT) {
            let base = format!("/{}", parts.join("/"));
            let mut stack = vec![(base.clone(), n)];
            while let Some((p, n)) = stack.pop() {
                dirs.push(p.clone());
                for e in self.dir_entries(&n)? {
                    if e.dir {
                        let child = self.get_inode(e.ino)?;
                        stack.push((format!("{p}/{}", e.name), child));
                    }
                }
            }
        }
        dirs.sort_by_key(|d| core::cmp::Reverse(d.len()));
        for d in dirs.iter().filter(|d| d.as_str() != "/") {
            let _ = self.remove(d, Cred::ROOT);
        }
        Ok(files.len())
    }

    /// (总字节数, 已用字节数)：只算数据区
    pub fn usage(&self) -> (u64, u64) {
        let total = (self.sb.blocks - self.sb.dstart) * BLOCK as u64;
        let used = (self.sb.dstart..self.sb.blocks)
            .filter(|b| self.bit(*b))
            .count() as u64;
        (total, used * BLOCK as u64)
    }

    /// (文件数, 目录数（不含根目录）)
    pub fn counts(&mut self) -> R<(usize, usize)> {
        let mut files = 0;
        let mut dirs = 0;
        let root = self.get_inode(ROOT_INO)?;
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            for e in self.dir_entries(&n)? {
                let c = self.get_inode(e.ino)?;
                if c.is_dir() {
                    dirs += 1;
                    stack.push(c);
                } else {
                    files += 1;
                }
            }
        }
        Ok((files, dirs))
    }

    /// 一致性检查：每个用到的块恰好被引用一次、位图和引用完全一致、目录项都指向在用的 inode、
    /// 没有在用却不在任何目录里的 inode。返回 (文件数, 目录数)。
    pub fn check(&mut self) -> Result<(usize, usize), String> {
        self.sync().map_err(|e| e.to_string())?;
        let mut refs: BTreeSet<u64> = BTreeSet::new();
        let mut seen: BTreeSet<u32> = BTreeSet::new();
        let (dstart, nblk) = (self.sb.dstart, self.sb.blocks);
        let add = |b: u64, refs: &mut BTreeSet<u64>| -> Result<(), String> {
            if b < dstart || b >= nblk {
                return Err(format!("block {b} outside the data area"));
            }
            if !refs.insert(b) {
                return Err(format!("block {b} is referenced twice"));
            }
            Ok(())
        };
        let (mut files, mut dirs) = (0, 0);
        let mut stack = vec![ROOT_INO];
        seen.insert(ROOT_INO);
        // 文件（不是目录）被几个目录项引用：硬链接时多于一个，必须等于 inode 的链接数
        let mut names: BTreeMap<u32, u32> = BTreeMap::new();
        while let Some(ino) = stack.pop() {
            let n = self.get_inode(ino).map_err(|e| e.to_string())?;
            if n.mode == 0 {
                return Err(format!("inode {ino} is free but referenced"));
            }
            let nblocks = n.size.div_ceil(BLOCK as u64);
            for idx in 0..nblocks {
                let b = self.bmap(&n, idx).map_err(|e| e.to_string())?;
                if b != 0 {
                    add(b, &mut refs)?;
                }
            }
            if n.ind != 0 {
                add(n.ind as u64, &mut refs)?;
            }
            if n.dind != 0 {
                add(n.dind as u64, &mut refs)?;
                let l1 = self.meta(n.dind as u64).map_err(|e| e.to_string())?;
                for i in 0..PPB as usize {
                    let p = rd32(&l1, i * 4);
                    if p != 0 {
                        add(p as u64, &mut refs)?;
                    }
                }
            }
            if n.is_dir() {
                for e in self.dir_entries(&n).map_err(|e| e.to_string())? {
                    let c = self.get_inode(e.ino).map_err(|e| e.to_string())?;
                    if c.is_dir() != e.dir || (c.mode & S_IFMT == S_IFLNK) != e.link {
                        return Err(format!("directory entry {} has the wrong type", e.name));
                    }
                    if !c.is_dir() {
                        *names.entry(e.ino).or_default() += 1;
                    }
                    if !seen.insert(e.ino) {
                        if c.is_dir() {
                            return Err(format!("directory inode {} is in two directories", e.ino));
                        }
                        // 硬链接：已经数过它的块了
                        continue;
                    }
                    if c.is_dir() {
                        dirs += 1;
                    } else {
                        files += 1;
                    }
                    stack.push(e.ino);
                }
            }
        }
        for b in self.sb.dstart..self.sb.blocks {
            if self.bit(b) != refs.contains(&b) {
                return Err(format!(
                    "block {b} is {} in the bitmap but {}",
                    if self.bit(b) { "used" } else { "free" },
                    if refs.contains(&b) {
                        "referenced"
                    } else {
                        "not referenced"
                    }
                ));
            }
        }
        for ino in 1..=self.sb.inodes as u32 {
            if self.get_inode(ino).map_err(|e| e.to_string())?.mode != 0 && !seen.contains(&ino) {
                return Err(format!("inode {ino} is in use but in no directory"));
            }
        }
        for (ino, k) in names {
            let n = self.get_inode(ino).map_err(|e| e.to_string())?;
            if n.nlink != k {
                return Err(format!(
                    "inode {ino} has link count {} but {k} name(s)",
                    n.nlink
                ));
            }
        }
        Ok((files, dirs))
    }

    // ------------------------------------------------------------ 崩溃记录

    /// 上次崩溃留下、还没报告的记录。
    pub fn crash_record(&mut self) -> Option<(u64, String)> {
        let b = self.read_raw(CRASH_BLOCK).ok()?;
        if &b[..8] != CMAGIC || b[20] != 0 {
            return None;
        }
        let n = (rd32(&b, 16) as usize).min(BLOCK - 32);
        Some((
            rd64(&b, 8),
            String::from_utf8_lossy(&b[32..32 + n]).into_owned(),
        ))
    }

    /// 报告过了：标记一下，下次开机不再报。
    pub fn crash_reported(&mut self) -> Result<(), String> {
        let mut b = self.read_raw(CRASH_BLOCK).map_err(|e| e.to_string())?;
        if &b[..8] == CMAGIC {
            b[20] = 1;
            self.dev.write(CRASH_SECTOR, &b)?;
            self.dev.flush()?;
        }
        Ok(())
    }

    // ------------------------------------------------------------ 回写的页缓存和预读

    /// 还没写回的块数、文件数
    pub fn dirty_blocks(&self) -> usize {
        self.dirty_count
    }
    pub fn dirty_files(&self) -> usize {
        self.dirty.len()
    }

    /// 读文件的 [off, off + len)：盘上的内容（顺序读时预读）盖上还没写回的块
    fn read_file_data(&mut self, ino: u32, n: &Inode, off: u64, len: usize) -> R<Vec<u8>> {
        let size = self.dirty.get(&ino).map_or(n.size, |d| d.size);
        if off >= size || len == 0 {
            return Ok(Vec::new());
        }
        let end = off.saturating_add(len as u64).min(size);
        // 预读：这次从上次读到的地方（或者文件开头）接着读时窗口翻倍（4 块起，最多 readahead_max 块），
        // 预读过的用掉一半时再往后读一个窗口（和 Linux 的异步预读一样，不是每次读都去碰盘）；跳着读不预读
        if off < n.size {
            let first = off / BLOCK as u64;
            let last = (end.min(n.size) - 1) / BLOCK as u64;
            let (next, win, ra_end) = self.ra.get(&ino).copied().unwrap_or((u64::MAX, 0, 0));
            let seq = first == next || first == 0;
            let max_idx = (n.size - 1) / BLOCK as u64;
            let (win, upto) = if seq {
                let w = (win * 2).clamp(4, self.readahead_max.max(4));
                if ra_end < last + (w as u64) / 2 {
                    (w, (last + w as u64).min(max_idx))
                } else {
                    (w, ra_end.max(last))
                }
            } else {
                (0, last)
            };
            self.fetch(n, first, upto)?;
            self.ra_blocks += upto.saturating_sub(ra_end.max(last));
            if self.ra.len() > 256 {
                self.ra.clear();
            }
            self.ra.insert(ino, (last + 1, win, upto));
        }
        let mut out = self.read_data(n, off, (end - off) as usize)?;
        out.resize((end - off) as usize, 0);
        if let Some(d) = self.dirty.get(&ino) {
            let b0 = off / BLOCK as u64;
            let b1 = (end - 1) / BLOCK as u64;
            for (idx, blk) in d.blocks.range(b0..=b1) {
                let bs = idx * BLOCK as u64;
                let s = bs.max(off);
                let e = (bs + BLOCK as u64).min(end);
                out[(s - off) as usize..(e - off) as usize]
                    .copy_from_slice(&blk[(s - bs) as usize..(e - bs) as usize]);
            }
        }
        Ok(out)
    }

    /// 写进回写缓存（`n` 是盘上的 inode）。空间不够时先把别的脏数据写回（写时复制的旧块放掉），还不够就 NoSpace，
    /// 所以盘满了在 `write` 的时候就报出来，不会等到回写时才丢数据。
    fn buffer_write(&mut self, ino: u32, off: u64, data: &[u8], append: bool) -> R<()> {
        let mut n = self.get_inode(ino)?;
        let size0 = self.dirty.get(&ino).map_or(n.size, |d| d.size);
        let at = if append { size0 } else { off };
        let end = at.checked_add(data.len() as u64).ok_or(FsError::TooBig)?;
        if end > (NDIRECT + PPB + PPB * PPB) * BLOCK as u64 {
            return Err(FsError::TooBig);
        }
        if data.is_empty() {
            return Ok(());
        }
        let (first, last) = (at / BLOCK as u64, (end - 1) / BLOCK as u64);
        let have = |fs: &Self, i: u64| {
            fs.dirty
                .get(&ino)
                .is_some_and(|d| d.blocks.contains_key(&i))
        };
        let new = (first..=last).filter(|i| !have(self, *i)).count() as u64;
        // 回写时每一块都要一块新块（写时复制），间接块、位图另外留一点
        let reserve = |k: u64| k + k / PPB + 8;
        if reserve(self.dirty_count as u64 + new) > self.free_blocks() {
            self.sync()?;
            // 这个文件自己也可能刚写回了：盘上的 inode 换了块
            n = self.get_inode(ino)?;
            let new = (first..=last).count() as u64;
            if reserve(new) > self.free_blocks() {
                return Err(FsError::NoSpace);
            }
        }
        let disk_blocks = n.size.div_ceil(BLOCK as u64);
        for idx in first..=last {
            let bs = idx * BLOCK as u64;
            let s = bs.max(at);
            let e = (bs + BLOCK as u64).min(end);
            if !have(self, idx) {
                let full = s == bs && e == bs + BLOCK as u64;
                let blk = if !full && idx < disk_blocks {
                    match self.bmap(&n, idx)? {
                        0 => vec![0u8; BLOCK],
                        b => self.data_block(b)?,
                    }
                } else {
                    vec![0u8; BLOCK]
                };
                let now = self.now;
                self.dirty
                    .entry(ino)
                    .or_insert_with(|| Dirty {
                        size: n.size,
                        mtime: n.mtime,
                        since: now,
                        ..Dirty::default()
                    })
                    .blocks
                    .insert(idx, blk);
                self.dirty_count += 1;
            }
            let d = self.dirty.get_mut(&ino).unwrap();
            let blk = d.blocks.get_mut(&idx).unwrap();
            blk[(s - bs) as usize..(e - bs) as usize]
                .copy_from_slice(&data[(s - at) as usize..(e - at) as usize]);
        }
        let now = self.now;
        let d = self.dirty.get_mut(&ino).unwrap();
        d.size = d.size.max(end);
        d.mtime = now;
        if self.dirty_count > self.dirty_limit {
            self.flush_ino(ino)?;
            // 还多（很多个文件各脏一点）：从最早脏的开始写
            while self.dirty_count > self.dirty_limit {
                let Some(oldest) = self
                    .dirty
                    .iter()
                    .min_by_key(|(_, d)| d.since)
                    .map(|(i, _)| *i)
                else {
                    break;
                };
                self.flush_ino(oldest)?;
            }
        }
        Ok(())
    }

    /// 扔掉一个文件没写回的数据（文件被截断、整个替换、删掉了）
    fn discard(&mut self, ino: u32) {
        if let Some(d) = self.dirty.remove(&ino) {
            self.dirty_count -= d.blocks.len();
        }
    }

    /// 改名、删除、改时间之前：路径指着的文件没写回的数据写回（`dropping` 而且是最后一个名字时扔掉）
    fn settle(&mut self, parts: &[&str], dropping: bool) -> R<()> {
        if self.dirty.is_empty() {
            return Ok(());
        }
        if let Ok((ino, n)) = self.walk(parts, Cred::ROOT) {
            if self.dirty.contains_key(&ino) {
                if dropping && n.nlink <= 1 {
                    self.discard(ino);
                } else {
                    self.flush_ino(ino)?;
                }
            }
        }
        Ok(())
    }

    /// 把一个文件没写回的数据写回：每 [`FLUSH_CHUNK`] 块一个事务（数据写到新块上、相邻的一次写；inode、间接块、
    /// 位图进日志）。写回失败时剩下的数据扔掉、返回错误（和 Linux 一样：回写失败的页不会一直留着，错误报给 fsync）。
    fn flush_ino(&mut self, ino: u32) -> R<()> {
        let Some(mut d) = self.dirty.remove(&ino) else {
            return Ok(());
        };
        self.dirty_count -= d.blocks.len();
        let idxs: Vec<u64> = d.blocks.keys().copied().collect();
        let nchunks = idxs.len().div_ceil(FLUSH_CHUNK).max(1);
        for ci in 0..nchunks {
            let ch =
                &idxs[(ci * FLUSH_CHUNK).min(idxs.len())..((ci + 1) * FLUSH_CHUNK).min(idxs.len())];
            let part: Vec<(u64, Vec<u8>)> = ch
                .iter()
                .map(|i| (*i, d.blocks.remove(i).unwrap()))
                .collect();
            // 最后一个事务才把长度设到底：中间崩溃时文件不会多出还没写的那一段
            let size = if ci + 1 == nchunks {
                d.size
            } else {
                d.size.min((ch[ch.len() - 1] + 1) * BLOCK as u64)
            };
            let mtime = d.mtime;
            let r = self.op(|fs| {
                let mut n = fs.get_inode(ino)?;
                if n.mode == 0 || n.is_dir() {
                    return Ok(());
                }
                let mut newb = Vec::with_capacity(part.len());
                for _ in &part {
                    newb.push(fs.alloc_block()?);
                }
                let mut i = 0;
                while i < part.len() {
                    let mut j = i + 1;
                    while j < part.len() && newb[j] == newb[j - 1] + 1 && j - i < RUN_MAX {
                        j += 1;
                    }
                    let mut buf = Vec::with_capacity((j - i) * BLOCK);
                    for (_, blk) in &part[i..j] {
                        buf.extend_from_slice(blk);
                    }
                    fs.dev.write(newb[i] * SPB, &buf).map_err(io)?;
                    i = j;
                }
                for (k, (idx, blk)) in part.iter().enumerate() {
                    let old = fs.bmap(&n, *idx)?;
                    fs.set_bmap(&mut n, *idx, newb[k] as u32)?;
                    if old != 0 {
                        fs.free_block(old);
                    }
                    fs.pc_put(newb[k], blk.clone());
                }
                n.size = n.size.max(size);
                n.mtime = mtime;
                n.ctime = mtime;
                fs.put_inode(ino, &n)
            });
            self.flushes += 1;
            self.flushed_blocks += part.len() as u64;
            r?;
        }
        // 只改了长度（写了 0 块）：上面的循环也做了一次事务
        Ok(())
    }

    /// 把所有没写回的数据写回（sync、卸载）。第一个错误返回，别的文件照样写。
    pub fn sync(&mut self) -> R<()> {
        let mut err = None;
        while let Some(ino) = self.dirty.keys().next().copied() {
            if let Err(e) = self.flush_ino(ino) {
                err.get_or_insert(e);
            }
        }
        err.map_or(Ok(()), Err)
    }

    /// fsync：这个文件没写回的数据写回（目录、不存在的文件什么也不做）
    pub fn fsync(&mut self, path: &str, c: Cred) -> R<()> {
        let parts = Self::split(path)?;
        let (ino, _) = self.walk(&parts, c)?;
        self.flush_ino(ino)
    }

    /// 后台回写：脏了超过 [`Fs::dirty_expire`] 秒的文件写回。返回写回了几个文件
    pub fn flush_expired(&mut self) -> usize {
        let now = self.now;
        let exp = self.dirty_expire;
        let due: Vec<u32> = self
            .dirty
            .iter()
            .filter(|(_, d)| now >= d.since.saturating_add(exp))
            .map(|(i, _)| *i)
            .collect();
        for ino in &due {
            let _ = self.flush_ino(*ino);
        }
        due.len()
    }

    /// 截断或者加长到 `size`（truncate / ftruncate；加长的部分读出来是 0）；要有写权限
    pub fn truncate_path(&mut self, path: &str, size: u64, c: Cred) -> R<()> {
        let parts = Self::split(path)?;
        if size > (NDIRECT + PPB + PPB * PPB) * BLOCK as u64 {
            return Err(FsError::TooBig);
        }
        self.settle(&parts, false)?;
        self.op(|fs| {
            let (ino, mut n) = fs.walk(&parts, c)?;
            if n.is_dir() {
                return Err(FsError::IsDir);
            }
            if !fs.may(&n, c, 2) {
                return Err(FsError::Access);
            }
            fs.truncate(&mut n, size)?;
            n.mtime = fs.now;
            n.ctime = fs.now;
            fs.put_inode(ino, &n)
        })
    }

    // ------------------------------------------------------------ 和 v1 一样的平铺接口（root 身份）

    pub fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>, String> {
        match self.read_file(name, Cred::ROOT) {
            Ok(d) => Ok(Some(d)),
            Err(FsError::NotFound) => Ok(None),
            Err(e) => Err(format!("{name}: {e}")),
        }
    }

    pub fn write(&mut self, name: &str, data: &[u8]) -> Result<(), String> {
        self.write_file(name, data, Cred::ROOT)
            .map_err(|e| format!("{name}: {e}"))
    }

    pub fn delete(&mut self, name: &str) -> Result<bool, String> {
        match self.remove(name, Cred::ROOT) {
            Ok(()) => Ok(true),
            Err(FsError::NotFound) => Ok(false),
            Err(e) => Err(format!("{name}: {e}")),
        }
    }

    /// 前缀下的所有文件（递归）：前缀以 `/` 结尾时就是这个目录下的文件。
    pub fn list(&mut self, prefix: &str) -> Vec<(String, u32)> {
        let dir = match prefix.rfind('/') {
            Some(0) | None => "/",
            Some(i) => &prefix[..i],
        };
        self.walk_files(dir)
            .unwrap_or_default()
            .into_iter()
            .filter(|(n, _)| n.starts_with(prefix))
            .map(|(n, l)| (n, l.min(u32::MAX as u64) as u32))
            .collect()
    }
}

/// 卸载（放掉文件系统）时把没写回的数据写回（出错就算了：没有人可以报）
impl<D: BlockDev> Drop for Fs<D> {
    fn drop(&mut self) {
        let _ = self.sync();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::rc::Rc;
    use core::cell::RefCell;

    /// 内存里的假磁盘；`budget` 到 0 以后的写入全部丢掉（模拟断电），`torn` 时最后一次写只写一部分扇区。
    #[derive(Clone)]
    struct Disk {
        data: Rc<RefCell<Vec<u8>>>,
        budget: Rc<RefCell<Option<usize>>>,
        torn: usize,
        writes: Rc<RefCell<usize>>,
        reads: Rc<RefCell<usize>>,
    }
    impl Disk {
        fn new(sectors: usize) -> Disk {
            Disk {
                data: Rc::new(RefCell::new(vec![0; sectors * SECTOR])),
                budget: Rc::new(RefCell::new(None)),
                torn: 0,
                writes: Rc::new(RefCell::new(0)),
                reads: Rc::new(RefCell::new(0)),
            }
        }
        fn snapshot(&self) -> Disk {
            Disk {
                data: Rc::new(RefCell::new(self.data.borrow().clone())),
                budget: Rc::new(RefCell::new(None)),
                torn: 0,
                writes: Rc::new(RefCell::new(0)),
                reads: Rc::new(RefCell::new(0)),
            }
        }
    }
    impl BlockDev for Disk {
        fn sectors(&self) -> u64 {
            (self.data.borrow().len() / SECTOR) as u64
        }
        fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), String> {
            *self.reads.borrow_mut() += 1;
            let o = lba as usize * SECTOR;
            buf.copy_from_slice(&self.data.borrow()[o..o + buf.len()]);
            Ok(())
        }
        fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), String> {
            *self.writes.borrow_mut() += 1;
            let mut b = self.budget.borrow_mut();
            let n = match *b {
                Some(0) => return Ok(()),
                Some(ref mut k) => {
                    *k -= 1;
                    if *k == 0 && self.torn > 0 {
                        (self.torn * SECTOR).min(buf.len())
                    } else {
                        buf.len()
                    }
                }
                None => buf.len(),
            };
            let o = lba as usize * SECTOR;
            self.data.borrow_mut()[o..o + n].copy_from_slice(&buf[..n]);
            Ok(())
        }
    }

    const U1000: Cred = Cred {
        uid: 1000,
        gid: 1000,
    };

    #[test]
    fn files_dirs_and_remount() {
        let d = Disk::new(16384);
        let mut fs = Fs::mount(d.clone()).unwrap();
        assert!(fs.info.formatted);
        fs.write("/data/a.txt", b"hello").unwrap();
        fs.write("/data/sub/b.txt", &[7u8; 10000]).unwrap();
        fs.mkdir("/empty", 0o755, Cred::ROOT, false).unwrap();
        assert_eq!(fs.read("/data/a.txt").unwrap().unwrap(), b"hello");
        let names: Vec<String> = fs
            .readdir("/data", Cred::ROOT)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["a.txt", "sub"]);
        assert!(fs.stat("/data/sub", Cred::ROOT).unwrap().is_dir());
        assert_eq!(fs.list("/data/").len(), 2);
        fs.check().unwrap();
        let mut fs = Fs::mount(d.snapshot()).unwrap();
        assert!(!fs.info.formatted);
        assert_eq!(
            fs.read("/data/sub/b.txt").unwrap().unwrap(),
            vec![7u8; 10000]
        );
        assert_eq!(fs.counts().unwrap(), (2, 3));
        assert_eq!(fs.remove("/data", Cred::ROOT), Err(FsError::NotEmpty));
        assert_eq!(fs.remove_tree("/data").unwrap(), 2);
        assert_eq!(fs.stat("/data", Cred::ROOT), Err(FsError::NotFound));
        assert_eq!(fs.usage().1, BLOCK as u64); // 根目录的一块（还有 /empty）
        fs.check().unwrap();
    }

    #[test]
    fn atime_relatime_and_utimes() {
        let d = Disk::new(16384);
        let mut fs = Fs::mount(d.clone()).unwrap();
        let c = Cred::ROOT;
        fs.now = 1000;
        fs.write_at("/f", 0, b"data", O_CREATE, 0o644, c).unwrap();
        let st = fs.stat("/f", c).unwrap();
        assert_eq!((st.mtime, st.ctime, st.atime), (1000, 1000, 1000));
        // 第一次读：atime 不比 mtime 新，记下
        fs.now = 2000;
        fs.read_file("/f", c).unwrap();
        assert_eq!(fs.stat("/f", c).unwrap().atime, 2000);
        assert_eq!(fs.atime_updates, 1);
        // 再读（还没过一天、文件没改）：不写盘
        let w = *d.writes.borrow();
        fs.now = 3000;
        fs.read_file("/f", c).unwrap();
        assert_eq!(fs.stat("/f", c).unwrap().atime, 2000);
        assert_eq!(*d.writes.borrow(), w, "relatime wrote on a repeated read");
        // 过了一天：记
        fs.now = 2000 + 86_400;
        fs.read_at("/f", 0, 1, c).unwrap();
        assert_eq!(fs.stat("/f", c).unwrap().atime, 2000 + 86_400);
        // 改了以后再读：记
        fs.now += 10;
        fs.write_at("/f", 0, b"x", 0, 0o644, c).unwrap();
        fs.now += 10;
        fs.read_file("/f", c).unwrap();
        let st = fs.stat("/f", c).unwrap();
        assert_eq!(st.atime, fs.now);
        assert_eq!(st.mtime, fs.now - 10);
        // 目录：readdir 也记
        fs.mkdir("/d", 0o755, c, false).unwrap();
        fs.now += 5;
        fs.readdir("/d", c).unwrap();
        assert_eq!(fs.stat("/d", c).unwrap().atime, fs.now);
        // noatime：不记
        fs.atime = ATIME_NONE;
        fs.now += 100_000;
        fs.read_file("/f", c).unwrap();
        assert_eq!(fs.stat("/f", c).unwrap().atime, st.atime);
        // utimes：属主设任意时间，别人（有写权限）只能设成现在
        fs.set_times("/f", Some(5), Some(6), false, c).unwrap();
        let st = fs.stat("/f", c).unwrap();
        assert_eq!((st.atime, st.mtime, st.ctime), (5, 6, fs.now));
        fs.chmod("/f", 0o666, c).unwrap();
        assert_eq!(
            fs.set_times("/f", Some(1), None, false, U1000),
            Err(FsError::Perm)
        );
        fs.set_times("/f", Some(fs.now), Some(fs.now), true, U1000)
            .unwrap();
        fs.chmod("/f", 0o644, c).unwrap();
        assert_eq!(
            fs.set_times("/f", Some(fs.now), Some(fs.now), true, U1000),
            Err(FsError::Access)
        );
        // 重新挂载以后还在
        fs.check().unwrap();
        let mut fs2 = Fs::mount(d.snapshot()).unwrap();
        assert_eq!(fs2.stat("/f", c).unwrap().atime, fs.now);
        fs2.check().unwrap();
    }

    #[test]
    fn writeback_buffers_until_fsync() {
        let d = Disk::new(16384);
        let mut fs = Fs::mount(d.clone()).unwrap();
        let c = Cred::ROOT;
        fs.now = 100;
        fs.write("/a", b"old").unwrap();
        let w0 = *d.writes.borrow();
        // 几次小写：都在内存里，盘上一次也没写
        for i in 0..20u64 {
            fs.write_at("/a", i * 100, &[b'x' + (i % 3) as u8; 100], 0, 0o644, c)
                .unwrap();
        }
        assert_eq!(*d.writes.borrow(), w0, "buffered writes reached the disk");
        assert_eq!(fs.dirty_files(), 1);
        assert_eq!(fs.dirty_blocks(), 1);
        // 读、stat、列目录都看得到
        let st = fs.stat("/a", c).unwrap();
        assert_eq!(st.size, 2000);
        let data = fs.read_file("/a", c).unwrap();
        assert_eq!(data.len(), 2000);
        assert_eq!(&data[100..103], b"yyy");
        assert_eq!(fs.walk_files("/").unwrap(), vec![("/a".into(), 2000)]);
        // 这时断电：盘上还是旧内容
        let mut crash = Fs::mount(d.snapshot()).unwrap();
        assert_eq!(crash.read_file("/a", c).unwrap(), b"old");
        crash.check().unwrap();
        drop(crash);
        // fsync：一次事务写回
        fs.fsync("/a", c).unwrap();
        assert_eq!(fs.flushes, 1);
        assert_eq!(fs.dirty_blocks(), 0);
        let mut after = Fs::mount(d.snapshot()).unwrap();
        assert_eq!(after.read_file("/a", c).unwrap(), data);
        after.check().unwrap();
        // 新文件：建文件马上落盘，数据先在内存里
        fs.write_at("/n", 0, &[5u8; 9000], O_CREATE, 0o600, c)
            .unwrap();
        let mut crash = Fs::mount(d.snapshot()).unwrap();
        assert_eq!(crash.stat("/n", c).unwrap().size, 0);
        drop(crash);
        // 卸载（放掉）时写回
        drop(fs);
        let mut fs = Fs::mount(d.snapshot()).unwrap();
        assert_eq!(fs.read_file("/n", c).unwrap(), vec![5u8; 9000]);
        assert_eq!(fs.stat("/n", c).unwrap().mode & 0o777, 0o600);
        fs.check().unwrap();
        // 关掉回写：每次写直接落盘
        fs.writeback = false;
        let w = *fs.dev.writes.borrow();
        fs.write_at("/n", 0, b"!", 0, 0o644, c).unwrap();
        assert!(*fs.dev.writes.borrow() > w);
    }

    #[test]
    fn writeback_survives_a_crash_at_every_write() {
        let base = Disk::new(8192);
        {
            let mut fs = Fs::mount(base.clone()).unwrap();
            fs.write("/d/f", b"A").unwrap();
            fs.write("/d/g", b"G").unwrap();
        }
        let c = Cred::ROOT;
        let mid: Vec<u8> = {
            let mut v = b"A".to_vec();
            v.extend(core::iter::repeat_n(b'B', 5000));
            v[100..200].fill(b'C');
            v
        };
        let mut fin = mid.clone();
        fin.extend(core::iter::repeat_n(b'D', 9000));
        let ops = |fs: &mut Fs<Disk>| {
            let _ = fs.write_at("/d/f", 0, &[b'B'; 5000], O_APPEND, 0o644, c);
            let _ = fs.write_at("/d/f", 100, &[b'C'; 100], 0, 0o644, c);
            let _ = fs.fsync("/d/f", c);
            let _ = fs.write_at("/d/f", 0, &[b'D'; 9000], O_APPEND, 0o644, c);
            let _ = fs.write_at("/d/tmp", 0, b"new g", O_CREATE, 0o644, c);
            // 写临时文件再改名盖掉旧的：改名之前先写回
            let _ = fs.rename("/d/tmp", "/d/g", c);
            let _ = fs.sync();
        };
        let probe = base.snapshot();
        ops(&mut Fs::mount(probe.clone()).unwrap());
        let total = *probe.writes.borrow();
        assert!(total > 10);
        for torn in [0, 3] {
            for cut in 0..=total {
                let mut d = base.snapshot();
                d.torn = torn;
                *d.budget.borrow_mut() = Some(cut);
                {
                    let mut fs = Fs::mount(d.clone()).unwrap();
                    ops(&mut fs);
                    // 放掉时不要再写（断电以后什么都写不进去）
                    fs.dirty.clear();
                    fs.dirty_count = 0;
                }
                let mut fs = Fs::mount(d.snapshot()).unwrap_or_else(|e| panic!("cut {cut}: {e}"));
                fs.check()
                    .unwrap_or_else(|e| panic!("cut {cut} torn {torn}: {e}"));
                let f = fs.read_file("/d/f", c).unwrap();
                assert!(
                    f == b"A" || f == mid || f == fin,
                    "cut {cut} torn {torn}: {} bytes",
                    f.len()
                );
                let g = fs.read_file("/d/g", c).unwrap();
                assert!(g == b"G" || g == b"new g", "cut {cut}: g = {g:?}");
                // 改名生效了，内容就一定是新的（不会是空文件）
                if fs.stat("/d/tmp", c).is_err() && g != b"G" {
                    assert_eq!(g, b"new g");
                }
            }
        }
    }

    #[test]
    fn writeback_limits_expiry_and_space() {
        let d = Disk::new(4096);
        let mut fs = Fs::mount(d.clone()).unwrap();
        let c = Cred::ROOT;
        // 脏块多了马上写回
        fs.dirty_limit = 8;
        fs.write_at("/big", 0, &[1u8; 20 * BLOCK], O_CREATE, 0o644, c)
            .unwrap();
        assert_eq!(fs.dirty_blocks(), 0);
        assert!(fs.flushes >= 1);
        // 到时间的写回
        fs.dirty_limit = 1024;
        fs.now = 1000;
        fs.write_at("/t", 0, b"tick", O_CREATE, 0o644, c).unwrap();
        fs.now = 1003;
        assert_eq!(fs.flush_expired(), 0);
        fs.now = 1005;
        assert_eq!(fs.flush_expired(), 1);
        assert_eq!(fs.dirty_files(), 0);
        // 盘满：write 自己报 NoSpace，不等到写回
        let mut err = None;
        for i in 0..200u64 {
            if let Err(e) = fs.write_at(
                "/fill",
                i * 64 * 1024,
                &[9u8; 64 * 1024],
                O_CREATE,
                0o644,
                c,
            ) {
                err = Some(e);
                break;
            }
        }
        assert_eq!(err, Some(FsError::NoSpace));
        fs.sync().unwrap();
        fs.check().unwrap();
        assert_eq!(fs.read_file("/big", c).unwrap(), vec![1u8; 20 * BLOCK]);
        // 删掉没写回的文件：数据直接扔掉
        fs.write_at("/gone", 0, &[3u8; 3 * BLOCK], O_CREATE, 0o644, c)
            .ok();
        fs.remove("/fill", c).unwrap();
        fs.write_at("/gone", 0, &[3u8; 3 * BLOCK], O_CREATE, 0o644, c)
            .unwrap();
        let f0 = fs.flushes;
        fs.remove("/gone", c).unwrap();
        assert_eq!(fs.flushes, f0);
        assert_eq!(fs.dirty_blocks(), 0);
        // 截断 / 加长
        fs.write_at("/tr", 0, b"0123456789", O_CREATE, 0o644, c)
            .unwrap();
        fs.truncate_path("/tr", 4, c).unwrap();
        assert_eq!(fs.read_file("/tr", c).unwrap(), b"0123");
        fs.truncate_path("/tr", 6000, c).unwrap();
        let t = fs.read_file("/tr", c).unwrap();
        assert_eq!(t.len(), 6000);
        assert!(t[4..].iter().all(|b| *b == 0));
        fs.check().unwrap();
    }

    #[test]
    fn readahead_batches_sequential_reads() {
        let d = Disk::new(16384);
        let data: Vec<u8> = (0..64 * BLOCK).map(|i| (i % 253) as u8).collect();
        {
            let mut fs = Fs::mount(d.clone()).unwrap();
            fs.write("/seq", &data).unwrap();
        }
        let c = Cred::ROOT;
        let mut fs = Fs::mount(d.snapshot()).unwrap();
        let mut got = Vec::new();
        for i in 0..64u64 {
            got.extend(fs.read_at("/seq", i * BLOCK as u64, BLOCK, c).unwrap());
        }
        assert_eq!(got, data);
        // 64 块顺序读：预读把它们合成了很少几个请求（一次最多 16 块）
        assert!(
            fs.data_reads <= 12,
            "sequential: {} data reads",
            fs.data_reads
        );
        assert!(fs.ra_blocks > 0);
        // 跳着读不预读
        let mut fs = Fs::mount(d.snapshot()).unwrap();
        for i in [40u64, 3, 60, 17, 29] {
            fs.read_at("/seq", i * BLOCK as u64, 10, c).unwrap();
        }
        assert_eq!(fs.data_reads, 5, "random: {}", fs.data_reads);
    }

    #[test]
    fn offsets_truncate_and_large_files() {
        let mut fs = Fs::mount(Disk::new(65536)).unwrap();
        let c = Cred::ROOT;
        fs.write_at("/f", 0, b"0123456789", O_CREATE, 0o644, c)
            .unwrap();
        fs.write_at("/f", 3, b"xyz", 0, 0o644, c).unwrap();
        fs.write_at("/f", 0, b"!", O_APPEND, 0o644, c).unwrap();
        assert_eq!(fs.read_file("/f", c).unwrap(), b"012xyz6789!");
        assert_eq!(fs.read_at("/f", 9, 100, c).unwrap(), b"9!");
        // 稀疏写：中间是 0
        fs.write_at("/f", 10000, b"end", 0, 0o644, c).unwrap();
        let d = fs.read_file("/f", c).unwrap();
        assert_eq!(d.len(), 10003);
        assert!(d[11..10000].iter().all(|b| *b == 0));
        // 截断后再写：尾部不能露出旧数据
        fs.write_at("/f", 0, b"ab", O_TRUNC, 0o644, c).unwrap();
        fs.write_at("/f", 5, b"c", 0, 0o644, c).unwrap();
        assert_eq!(fs.read_file("/f", c).unwrap(), b"ab\0\0\0c");
        // 用到一级和二级间接块的大文件
        let big: Vec<u8> = (0..(5 << 20)).map(|i| (i % 251) as u8).collect();
        fs.write("/big", &big).unwrap();
        assert_eq!(fs.read("/big").unwrap().unwrap(), big);
        fs.check().unwrap();
        fs.write("/big", b"small").unwrap();
        fs.check().unwrap();
        let (_, used) = fs.usage();
        assert!(used < 64 * 1024, "blocks were not freed: {used}");
    }

    #[test]
    fn permissions() {
        let mut fs = Fs::mount(Disk::new(16384)).unwrap();
        fs.mkdir("/srv", 0o755, Cred::ROOT, false).unwrap();
        fs.write("/srv/ro.txt", b"root's").unwrap();
        // 普通用户：能读 0644，不能写，不能在 0755 的目录里建文件
        assert_eq!(fs.read_file("/srv/ro.txt", U1000).unwrap(), b"root's");
        assert_eq!(
            fs.write_file("/srv/ro.txt", b"x", U1000),
            Err(FsError::Access)
        );
        assert_eq!(fs.write_file("/srv/new", b"x", U1000), Err(FsError::Access));
        assert_eq!(fs.remove("/srv/ro.txt", U1000), Err(FsError::Access));
        assert_eq!(fs.chmod("/srv/ro.txt", 0o666, U1000), Err(FsError::Perm));
        assert_eq!(
            fs.chown("/srv/ro.txt", 1000, 1000, U1000),
            Err(FsError::Perm)
        );
        // 给他一个目录
        fs.mkdir("/home/u", 0o700, Cred::ROOT, true).unwrap();
        fs.chown("/home/u", 1000, 1000, Cred::ROOT).unwrap();
        fs.write_file("/home/u/mine", b"secret", U1000).unwrap();
        fs.chmod("/home/u/mine", 0o600, U1000).unwrap();
        let st = fs.stat("/home/u/mine", U1000).unwrap();
        assert_eq!((st.uid, st.gid, st.mode & 0o777), (1000, 1000, 0o600));
        // 别人进不了 0700 的目录
        let other = Cred {
            uid: 2000,
            gid: 2000,
        };
        assert_eq!(fs.read_file("/home/u/mine", other), Err(FsError::Access));
        assert_eq!(fs.readdir("/home/u", other), Err(FsError::Access));
        // 组权限
        fs.chmod("/home/u", 0o750, Cred::ROOT).unwrap();
        fs.chmod("/home/u/mine", 0o640, Cred::ROOT).unwrap();
        let same_group = Cred {
            uid: 3000,
            gid: 1000,
        };
        assert_eq!(fs.read_file("/home/u/mine", same_group).unwrap(), b"secret");
        assert_eq!(
            fs.write_file("/home/u/mine", b"x", same_group),
            Err(FsError::Access)
        );
        // 权限在重新挂载后还在
        let d = fs.dev.snapshot();
        let mut fs = Fs::mount(d).unwrap();
        assert_eq!(fs.read_file("/home/u/mine", other), Err(FsError::Access));
        fs.check().unwrap();
    }

    #[test]
    fn errors_are_atomic() {
        // 数据区很小：写到一半没空间，整个操作撤销，什么都不留下
        let mut fs = Fs::mount(Disk::new(64 * 8 + 400)).unwrap();
        fs.write("/keep", b"kept").unwrap();
        let before = fs.usage();
        let e = fs.write("/huge/file", &vec![1u8; 4 << 20]).unwrap_err();
        assert!(e.contains("no space"), "{e}");
        assert_eq!(fs.usage(), before);
        assert_eq!(fs.stat("/huge", Cred::ROOT), Err(FsError::NotFound));
        fs.check().unwrap();
        assert_eq!(fs.read("/keep").unwrap().unwrap(), b"kept");
    }

    /// 在每一次磁盘写入处断电（整块写入，或者只写了一部分扇区），重新挂载后文件系统一致，
    /// 每个文件要么是旧内容、要么是新内容。
    #[test]
    fn links_symlinks_and_rename() {
        let mut fs = Fs::mount(Disk::new(4096)).unwrap();
        let r = Cred::ROOT;
        fs.write("/d/a", b"hello").unwrap();
        fs.link("/d/a", "/d/b", r).unwrap();
        assert_eq!(fs.stat("/d/a", r).unwrap().nlink, 2);
        assert_eq!(
            fs.stat("/d/a", r).unwrap().ino,
            fs.stat("/d/b", r).unwrap().ino
        );
        assert_eq!(fs.link("/d/a", "/d/b", r), Err(FsError::Exists));
        assert_eq!(fs.link("/d", "/e", r), Err(FsError::Perm));
        fs.write_at("/d/b", 5, b" world", 0, 0o644, r).unwrap();
        assert_eq!(fs.read("/d/a").unwrap().unwrap(), b"hello world");
        fs.check().unwrap();
        fs.remove("/d/a", r).unwrap();
        assert_eq!(fs.stat("/d/b", r).unwrap().nlink, 1);
        assert_eq!(fs.read("/d/b").unwrap().unwrap(), b"hello world");
        fs.check().unwrap();
        fs.symlink("../d/b", "/d/l", r).unwrap();
        assert_eq!(fs.readlink("/d/l", r).unwrap(), "../d/b");
        assert_eq!(fs.stat("/d/l", r).unwrap().mode & S_IFMT, S_IFLNK);
        assert!(fs.readlink("/d/b", r).is_err());
        assert!(fs
            .readdir("/d", r)
            .unwrap()
            .iter()
            .any(|e| e.name == "l" && e.link));
        fs.mknod("/d/sock", S_IFSOCK | 0o755, r).unwrap();
        assert_eq!(fs.stat("/d/sock", r).unwrap().mode & S_IFMT, S_IFSOCK);
        assert_eq!(
            fs.mknod("/d/sock", S_IFSOCK | 0o755, r),
            Err(FsError::Exists)
        );
        // 改名：同一个目录、跨目录、替换已有的文件、目录搬家、不能搬进自己下面
        fs.rename("/d/b", "/d/c", r).unwrap();
        assert!(fs.stat("/d/b", r).is_err());
        fs.mkdir("/x/y", 0o755, r, true).unwrap();
        fs.write("/x/y/old", b"old").unwrap();
        fs.rename("/d/c", "/x/y/old", r).unwrap();
        assert_eq!(fs.read("/x/y/old").unwrap().unwrap(), b"hello world");
        fs.rename("/x/y", "/d/z", r).unwrap();
        assert_eq!(fs.read("/d/z/old").unwrap().unwrap(), b"hello world");
        assert!(fs.rename("/d", "/d/z/in", r).is_err());
        fs.mkdir("/full/q", 0o755, r, true).unwrap();
        assert_eq!(fs.rename("/d/z", "/full", r), Err(FsError::NotEmpty));
        assert_eq!(fs.rename("/d/l", "/d/z", r), Err(FsError::IsDir));
        fs.check().unwrap();
        // 权限：别人不能在 root 的目录里改名
        let u = Cred {
            uid: 1000,
            gid: 1000,
        };
        assert_eq!(fs.rename("/d/l", "/d/l2", u), Err(FsError::Access));
        // 重新挂载以后都还在
        let d = fs.dev.clone();
        let mut fs = Fs::mount(d).unwrap();
        assert_eq!(fs.readlink("/d/l", r).unwrap(), "../d/b");
        assert_eq!(fs.read("/d/z/old").unwrap().unwrap(), b"hello world");
        fs.check().unwrap();
    }

    #[test]
    fn page_cache_serves_repeated_reads() {
        let d = Disk::new(4096);
        let mut fs = Fs::mount(d.clone()).unwrap();
        fs.write("/big", &[7u8; 5 * BLOCK]).unwrap();
        let r0 = *d.reads.borrow();
        for _ in 0..3 {
            assert_eq!(fs.read("/big").unwrap().unwrap(), vec![7u8; 5 * BLOCK]);
        }
        // 写的时候已经放进缓存：读不下到设备（元数据块也在自己的缓存里）
        assert_eq!(*d.reads.borrow(), r0);
        assert!(fs.pc_hits >= 15);
        // 改了以后读到新内容
        fs.write_at("/big", 10, b"xyz", 0, 0o644, Cred::ROOT)
            .unwrap();
        assert_eq!(
            &fs.read_at("/big", 8, 6, Cred::ROOT).unwrap(),
            &[7, 7, b'x', b'y', b'z', 7]
        );
        // 容量小时淘汰，照样读得对
        fs.page_cache_blocks = 2;
        fs.write("/other", &[1u8; 4 * BLOCK]).unwrap();
        assert_eq!(fs.read("/big").unwrap().unwrap()[BLOCK * 4], 7);
        assert!(fs.pcache.len() <= 2);
        let mut fs2 = Fs::mount(d.snapshot()).unwrap();
        assert_eq!(fs2.read("/other").unwrap().unwrap(), vec![1u8; 4 * BLOCK]);
        // 4 块是盘上相邻的：预读一次请求读进来
        assert!(
            (1..=2).contains(&fs2.data_reads),
            "data reads {}",
            fs2.data_reads
        );
    }

    #[test]
    fn rename_and_link_survive_a_crash_at_every_write() {
        let base = Disk::new(8192);
        {
            let mut fs = Fs::mount(base.clone()).unwrap();
            fs.write("/a/one", b"one").unwrap();
            fs.write("/b/two", b"two").unwrap();
        }
        let ops = |fs: &mut Fs<Disk>| {
            let _ = fs.rename("/a/one", "/b/moved", Cred::ROOT);
            let _ = fs.link("/b/two", "/a/two-link", Cred::ROOT);
            let _ = fs.rename("/b/two", "/b/moved", Cred::ROOT);
            let _ = fs.symlink("/b/moved", "/a/sym", Cred::ROOT);
        };
        let probe = base.snapshot();
        ops(&mut Fs::mount(probe.clone()).unwrap());
        let total = *probe.writes.borrow();
        for cut in 0..=total {
            let d = base.snapshot();
            *d.budget.borrow_mut() = Some(cut);
            ops(&mut Fs::mount(d.clone()).unwrap());
            let mut fs = Fs::mount(d.snapshot()).unwrap_or_else(|e| panic!("cut {cut}: {e}"));
            fs.check().unwrap_or_else(|e| panic!("cut {cut}: {e}"));
            // "one" 的内容总在某一个名字下面，不会丢也不会有两份
            let a = fs.read("/a/one").unwrap();
            let m = fs.read("/b/moved").unwrap();
            assert!(
                a.as_deref() == Some(b"one".as_slice()) || m.is_some(),
                "cut {cut}: one is lost"
            );
            if let Ok(t) = fs.readlink("/a/sym", Cred::ROOT) {
                assert_eq!(t, "/b/moved");
            }
        }
    }

    #[test]
    fn crash_at_every_write() {
        let base = Disk::new(8192);
        {
            let mut fs = Fs::mount(base.clone()).unwrap();
            fs.write("/a/one", b"old one").unwrap();
            fs.write("/a/two", &[2u8; 6000]).unwrap();
        }
        let ops = |fs: &mut Fs<Disk>| {
            let _ = fs.write("/a/one", b"new one, longer than before");
            let _ = fs.write("/a/three", &[3u8; 9000]);
            let _ = fs.remove("/a/two", Cred::ROOT);
            let _ = fs.mkdir("/b/c", 0o700, Cred::ROOT, true);
        };
        // 先数一遍总共要写几次
        let probe = base.snapshot();
        ops(&mut Fs::mount(probe.clone()).unwrap());
        let total = *probe.writes.borrow();
        assert!(total > 20);
        for torn in [0, 3] {
            for cut in 0..=total {
                let mut d = base.snapshot();
                d.torn = torn;
                *d.budget.borrow_mut() = Some(cut);
                ops(&mut Fs::mount(d.clone()).unwrap());
                let mut fs = Fs::mount(d.snapshot()).unwrap_or_else(|e| panic!("cut {cut}: {e}"));
                fs.check()
                    .unwrap_or_else(|e| panic!("cut {cut} torn {torn}: {e}"));
                let one = fs.read("/a/one").unwrap().unwrap();
                assert!(
                    one == b"old one" || one == b"new one, longer than before",
                    "cut {cut}: {one:?}"
                );
                if let Some(t) = fs.read("/a/three").unwrap() {
                    assert_eq!(t, vec![3u8; 9000], "cut {cut}");
                }
                if let Some(t) = fs.read("/a/two").unwrap() {
                    assert_eq!(t, vec![2u8; 6000], "cut {cut}");
                }
            }
        }
    }

    #[test]
    fn migrates_v1_disks() {
        let d = Disk::new(4096);
        {
            let mut v1 = crate::akfs::Fs::mount(d.clone()).unwrap();
            v1.write("/hostpath/data/hello.txt", b"hello v1").unwrap();
            v1.write("/local-path/pvc-1/notes", &[9u8; 3000]).unwrap();
        }
        let mut fs = Fs::mount(d.clone()).unwrap();
        assert_eq!(fs.info.migrated, Some(2));
        assert_eq!(
            fs.read("/hostpath/data/hello.txt").unwrap().unwrap(),
            b"hello v1"
        );
        assert!(fs.stat("/local-path/pvc-1", Cred::ROOT).unwrap().is_dir());
        fs.check().unwrap();
        // 再挂一次就是 v2 了
        let fs = Fs::mount(d.snapshot()).unwrap();
        assert_eq!(fs.info.migrated, None);
    }

    #[test]
    fn crash_record_round_trip() {
        let d = Disk::new(4096);
        let mut fs = Fs::mount(d.clone()).unwrap();
        assert_eq!(fs.crash_record(), None);
        let mut blk = [0u8; BLOCK];
        encode_crash("!!! kernel panic: test", 7, &mut blk);
        fs.dev.write(CRASH_SECTOR, &blk).unwrap();
        let mut fs = Fs::mount(d.snapshot()).unwrap();
        assert_eq!(
            fs.crash_record(),
            Some((7, "!!! kernel panic: test".to_string()))
        );
        fs.crash_reported().unwrap();
        assert_eq!(fs.crash_record(), None);
        fs.check().unwrap();
    }
}
