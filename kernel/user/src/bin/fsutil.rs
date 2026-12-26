//! 文件系统小工具（集成测试用）：参数是一串操作，按顺序执行，每步打印结果；
//! 第一个失败的操作的 errno 作为退出码（全部成功退出 0）。
//!
//! 操作：`mkdir 路径 权限`、`write 路径 内容`、`append 路径 内容`、`cat 路径`、`ls 路径`、
//! `stat 路径`、`chmod 路径 权限`、`chown 路径 uid gid`、`rm 路径`、`id`。权限是八进制。
#![no_std]
#![no_main]
use ak_user::*;

fn oct(s: &str) -> u32 {
    u32::from_str_radix(s, 8).unwrap_or(0o644)
}

fn main(args: &[&str], _env: &[&str]) -> i32 {
    let mut i = 1;
    let mut first_err = 0i64;
    let mut buf = [0u8; 4096];
    while i < args.len() {
        let op = args[i];
        let a = |k: usize| args.get(i + k).copied().unwrap_or("");
        let (r, used) = match op {
            "id" => {
                let (u, g) = getuid();
                println!("id: uid={u} gid={g}");
                (0, 1)
            }
            "mkdir" => (fs_mkdir(a(1), oct(a(2))), 3),
            "write" => (fs_write(a(1), 0, a(2).as_bytes(), O_CREATE | O_TRUNC), 3),
            "append" => (fs_write(a(1), 0, a(2).as_bytes(), O_CREATE | O_APPEND), 3),
            "cat" => {
                let n = fs_read(a(1), 0, &mut buf);
                if n >= 0 {
                    println!(
                        "cat {}: {}",
                        a(1),
                        core::str::from_utf8(&buf[..n as usize]).unwrap_or("?")
                    );
                }
                (n, 2)
            }
            "ls" => {
                let n = fs_readdir(a(1), &mut buf);
                if n >= 0 {
                    let s = core::str::from_utf8(&buf[..n as usize]).unwrap_or("?");
                    println!("ls {}: {}", a(1), s.replace('\n', " "));
                }
                (n, 2)
            }
            "stat" => match fs_stat(a(1)) {
                Ok(st) => {
                    println!(
                        "stat {}: mode={:o} uid={} gid={} size={}",
                        a(1),
                        st.mode,
                        st.uid,
                        st.gid,
                        st.size
                    );
                    (0, 2)
                }
                Err(e) => (e, 2),
            },
            "chmod" => (fs_chmod(a(1), oct(a(2))), 3),
            "chown" => (
                fs_chown(a(1), a(2).parse().unwrap_or(0), a(3).parse().unwrap_or(0)),
                4,
            ),
            "rm" => (fs_unlink(a(1)), 2),
            _ => {
                println!("fsutil: unknown operation {op}");
                return 22;
            }
        };
        let what = match r {
            -1 => " (operation not permitted)",
            -2 => " (no such file or directory)",
            -13 => " (permission denied)",
            -17 => " (file exists)",
            -30 => " (read-only file system)",
            -39 => " (directory not empty)",
            _ => "",
        };
        if r < 0 {
            println!("{op} {}: error {r}{what}", a(1));
            if first_err == 0 {
                first_err = -r;
            }
        } else if !matches!(op, "cat" | "ls" | "stat" | "id") {
            println!("{op} {}: ok", a(1));
        }
        i += used;
    }
    first_err as i32
}
entry!(main);
