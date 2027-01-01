//! akfs：在宿主机上操作节点磁盘镜像（akfs v2，和内核用的是同一份代码 ak_proto::akfs2）。
//!
//! ```text
//! akfs mkfs  <镜像>                          格式化（镜像不存在时先建一个 64 MiB 的）
//! akfs put   <镜像> <磁盘路径> <本地文件> [--mode 755] [--uid N] [--gid N]
//! akfs get   <镜像> <磁盘路径>               内容写到 stdout
//! akfs mkdir <镜像> <磁盘路径> [--mode 755] [--uid N] [--gid N]
//! akfs ls    <镜像> [目录]                   递归列出：权限 uid gid 大小 路径
//! akfs fsck  <镜像>                          一致性检查（重放没做完的日志）
//! akfs crash <镜像>                          内核上次崩溃留下的记录（还没报告给控制面的）
//! ```
//! 镜像不能同时被 QEMU 打开。v1 镜像挂载时会自动迁移成 v2。
use ak_proto::akfs::{BlockDev, SECTOR};
use ak_proto::akfs2::{Cred, Fs};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::process::exit;

struct Img(File, u64);

impl BlockDev for Img {
    fn sectors(&self) -> u64 {
        self.1 / SECTOR as u64
    }
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), String> {
        self.0
            .seek(SeekFrom::Start(lba * SECTOR as u64))
            .and_then(|_| self.0.read_exact(buf))
            .map_err(|e| e.to_string())
    }
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), String> {
        self.0
            .seek(SeekFrom::Start(lba * SECTOR as u64))
            .and_then(|_| self.0.write_all(buf))
            .map_err(|e| e.to_string())
    }
    fn flush(&mut self) -> Result<(), String> {
        self.0.sync_data().map_err(|e| e.to_string())
    }
}

fn die(m: &str) -> ! {
    eprintln!("akfs: {m}");
    exit(1)
}

fn opt(args: &mut Vec<String>, k: &str) -> Option<String> {
    let i = args.iter().position(|a| a == k)?;
    if i + 1 >= args.len() {
        die(&format!("{k} needs a value"));
    }
    let v = args.remove(i + 1);
    args.remove(i);
    Some(v)
}

fn open(path: &str, create: bool) -> Fs<Img> {
    if create && std::fs::metadata(path).is_err() {
        let f = File::create(path).unwrap_or_else(|e| die(&format!("{path}: {e}")));
        f.set_len(64 << 20).unwrap_or_else(|e| die(&e.to_string()));
    }
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap_or_else(|e| die(&format!("{path}: {e}")));
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut fs = Fs::mount(Img(f, len)).unwrap_or_else(|e| die(&e));
    fs.now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some(n) = fs.info.migrated {
        eprintln!("akfs: migrated {n} file(s) from akfs v1");
    }
    if fs.info.replayed {
        eprintln!("akfs: replayed an unfinished journal transaction");
    }
    fs
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mode = opt(&mut args, "--mode")
        .map(|m| u32::from_str_radix(&m, 8).unwrap_or_else(|_| die("--mode is octal")));
    let uid: u32 = opt(&mut args, "--uid")
        .map(|u| u.parse().unwrap_or_else(|_| die("--uid")))
        .unwrap_or(0);
    let gid: u32 = opt(&mut args, "--gid")
        .map(|u| u.parse().unwrap_or_else(|_| die("--gid")))
        .unwrap_or(uid);
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["mkfs", img] => {
            let mut fs = open(img, true);
            if !fs.info.formatted {
                // 已经是 akfs：重新格式化（先卸载，再在同一个镜像上格式化）
                drop(fs);
                let f = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(img)
                    .unwrap_or_else(|e| die(&format!("{img}: {e}")));
                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                fs = Fs::format(Img(f, len)).unwrap_or_else(|e| die(&e));
            }
            let (t, _) = fs.usage();
            println!("{img}: akfs v2, {} MiB of data blocks", t >> 20);
        }
        ["put", img, path, local] => {
            let data = std::fs::read(local).unwrap_or_else(|e| die(&format!("{local}: {e}")));
            let mut fs = open(img, false);
            fs.write_file(path, &data, Cred::ROOT)
                .unwrap_or_else(|e| die(&format!("{path}: {e}")));
            if uid != 0 || gid != 0 {
                fs.chown(path, uid, gid, Cred::ROOT)
                    .unwrap_or_else(|e| die(&e.to_string()));
            }
            fs.chmod(path, mode.unwrap_or(0o644), Cred::ROOT)
                .unwrap_or_else(|e| die(&e.to_string()));
            println!("{path}: {} bytes", data.len());
        }
        ["mkdir", img, path] => {
            let mut fs = open(img, false);
            fs.mkdir(path, mode.unwrap_or(0o755), Cred::ROOT, true)
                .unwrap_or_else(|e| die(&e.to_string()));
            if uid != 0 || gid != 0 {
                fs.chown(path, uid, gid, Cred::ROOT)
                    .unwrap_or_else(|e| die(&e.to_string()));
            }
        }
        ["get", img, path] => {
            let mut fs = open(img, false);
            let d = fs
                .read_file(path, Cred::ROOT)
                .unwrap_or_else(|e| die(&format!("{path}: {e}")));
            std::io::stdout()
                .write_all(&d)
                .unwrap_or_else(|e| die(&e.to_string()));
        }
        ["ls", img, rest @ ..] => {
            let mut fs = open(img, false);
            let dir = rest.first().copied().unwrap_or("/");
            for (p, _) in fs.walk_files(dir).unwrap_or_else(|e| die(&e.to_string())) {
                let st = fs
                    .stat(&p, Cred::ROOT)
                    .unwrap_or_else(|e| die(&e.to_string()));
                println!(
                    "{:o} {} {} {} {p}",
                    st.mode & 0o7777,
                    st.uid,
                    st.gid,
                    st.size
                );
            }
        }
        ["fsck", img] => {
            let mut fs = open(img, false);
            match fs.check() {
                Ok((f, d)) => println!("{img}: clean, {f} file(s), {d} dir(s)"),
                Err(e) => die(&format!("{img}: {e}")),
            }
        }
        ["crash", img] => {
            let mut fs = open(img, false);
            match fs.crash_record() {
                Some((ts, t)) => println!("crash at unix time {ts}:\n{}", t.trim()),
                None => {
                    println!("no unreported crash record");
                    exit(2)
                }
            }
        }
        _ => {
            eprintln!(
                "usage: akfs mkfs|put|get|mkdir|ls|fsck|crash <image> ...  (see the top of crates/ak-proto/src/bin/akfs.rs)"
            );
            exit(2)
        }
    }
}
