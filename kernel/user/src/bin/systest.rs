//! 系统调用自检：时间、睡眠、让出、随机数、内存增长、工具调用（含权限检查）、文件系统。
//! 参数：要测的目录（在一个可写的卷里，比如 hostPath 挂载点）；没有参数时跳过文件系统部分。
#![no_std]
#![no_main]
extern crate alloc;
use ak_user::*;

struct T {
    ok: u32,
    n: u32,
}
impl T {
    fn check(&mut self, what: &str, good: bool, detail: &str) {
        self.n += 1;
        if good {
            self.ok += 1;
            println!("ok   {what} {detail}");
        } else {
            println!("FAIL {what} {detail}");
        }
    }
}

fn s(b: &[u8], n: i64) -> &str {
    if n < 0 {
        return "";
    }
    core::str::from_utf8(&b[..n as usize]).unwrap_or("?")
}

fn main(args: &[&str], _env: &[&str]) -> i32 {
    let mut t = T { ok: 0, n: 0 };
    let t0 = time(0);
    sleep_ms(50);
    let t1 = time(0);
    t.check("sleep", t1 - t0 >= 50, &alloc::format!("{}ms", t1 - t0));
    yield_now();
    t.check("unix time", time(1) > 1_600_000_000, "");
    t.check("cpu time", time(2) >= 0, "");
    let mut r = [0u8; 32];
    let n = random(&mut r);
    t.check("random", n == 32 && r.iter().any(|b| *b != 0), "");
    let g = grow(8192);
    t.check("grow", g > 0, "");
    if g > 0 {
        unsafe { core::ptr::write_volatile((g + 8000) as *mut u8, 7) };
    }
    let v: alloc::vec::Vec<u64> = (0..10000).collect();
    t.check("heap", v.iter().sum::<u64>() == 49995000, "");
    let mut out = [0u8; 256];
    let n = tool("node", &[], &mut out);
    t.check("tool node", n > 0, s(&out, n));
    let n = tool("kv!", &["user-key", "from-ring3"], &mut out);
    let m = tool("kv@", &["user-key"], &mut out);
    t.check(
        "tool kv (caps=kv)",
        n >= 0 && s(&out, m) == "from-ring3",
        s(&out, m),
    );
    let n = tool("http", &["GET", "http://10.0.2.2/", ""], &mut out);
    t.check(
        "tool http denied without the cap",
        n == -EPERM,
        s(&out, out.iter().position(|b| *b == 0).unwrap_or(0) as i64),
    );
    let n = tool("nosuchtool", &[], &mut out);
    t.check("unknown tool", n < 0, "");
    let bad = unsafe { syscall6(SYS_WRITE, 1, 0xffff_8000_0000_0000, 8, 0, 0, 0) };
    t.check("bad pointer is EFAULT", bad == -EFAULT, "");
    let nosys = unsafe { syscall6(999, 0, 0, 0, 0, 0, 0) };
    t.check("unknown syscall is ENOSYS", nosys == -38, "");
    if let Some(dir) = args.get(1) {
        let d = alloc::format!("{dir}/systest");
        let _ = fs_mkdir(&d, 0o755);
        let st = fs_stat(&d);
        t.check(
            "mkdir + stat",
            st.map(|s| s.mode & 0o170000 == 0o040000).unwrap_or(false),
            "",
        );
        let f = alloc::format!("{d}/a.txt");
        let w = fs_write(&f, 0, b"hello ", O_CREATE | O_TRUNC);
        let w2 = fs_write(&f, 0, b"world\n", O_APPEND);
        let mut b = [0u8; 64];
        let n = fs_read(&f, 0, &mut b);
        t.check(
            "write + append + read",
            w == 6 && w2 == 6 && s(&b, n) == "hello world\n",
            s(&b, n),
        );
        let n = fs_read(&f, 6, &mut b);
        t.check("read at offset", s(&b, n) == "world\n", "");
        let _ = fs_write(&f, 0, b"J", 0);
        let n = fs_read(&f, 0, &mut b);
        t.check("overwrite in place", s(&b, n) == "Jello world\n", s(&b, n));
        let n = fs_readdir(&d, &mut b);
        t.check("readdir", s(&b, n).contains("a.txt"), s(&b, n));
        let c = fs_chmod(&f, 0o600);
        let st = fs_stat(&f).unwrap_or_default();
        t.check(
            "chmod",
            c == 0 && st.mode & 0o777 == 0o600,
            &alloc::format!("mode={:o}", st.mode),
        );
        let (uid, _) = getuid();
        t.check(
            "owner is the pod user",
            st.uid == uid && st.size == 12,
            &alloc::format!("uid={}", st.uid),
        );
        let sub = alloc::format!("{d}/sub");
        let _ = fs_mkdir(&sub, 0o700);
        let e = fs_unlink(&d);
        t.check("non-empty directory is not removed", e < 0, "");
        let _ = fs_unlink(&sub);
        let u = fs_unlink(&f);
        let gone = fs_stat(&f);
        t.check("unlink", u == 0 && gone.err() == Some(-ENOENT), "");
        let _ = fs_unlink(&d);
        let n = fs_read("/no/such/mount/x", 0, &mut b);
        t.check("path outside the mounts", n < 0, "");
    }
    println!("systest: {}/{} ok", t.ok, t.n);
    if t.ok == t.n {
        0
    } else {
        1
    }
}
entry!(main);
