//! 链接脚本，以及把 kernel/user 里的用户态测试程序编出来嵌进内核（启动自检用）。
use std::path::PathBuf;
use std::process::Command;

const USER_BINS: &[&str] = &["hello", "evil", "systest", "edge"];

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg=-T{dir}/linker.ld");
    println!("cargo:rustc-link-arg=--no-dynamic-linker");
    println!("cargo:rerun-if-changed=linker.ld");
    println!("cargo:rerun-if-changed=user/src");
    println!("cargo:rerun-if-changed=user/Cargo.toml");
    println!("cargo:rerun-if-changed=user/.cargo/config.toml");

    // 用户程序是单独的 cargo 包（目标 x86_64-unknown-none，静态 PIE）：在它自己的目录里调 cargo，
    // 让它读到 user/.cargo/config.toml；目标目录放在 OUT_DIR 下，不和内核的构建抢锁
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let user = PathBuf::from(&dir).join("user");
    let target_dir = out.join("user-target");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(&user)
        .args(["build", "--release", "--locked", "--target-dir"])
        .arg(&target_dir);
    // 外层 cargo 给内核设的环境（RUSTFLAGS、目标目录、编译器包装）不能传给内层
    for v in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET",
        "CARGO_BUILD_RUSTFLAGS",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_MAKEFLAGS",
        "CARGO_PRIMARY_PACKAGE",
    ] {
        cmd.env_remove(v);
    }
    let st = cmd.status().expect("run cargo for kernel/user");
    assert!(
        st.success(),
        "building the user-mode test programs (kernel/user) failed"
    );
    for b in USER_BINS {
        let src = target_dir.join("x86_64-unknown-none/release").join(b);
        std::fs::copy(&src, out.join(b)).unwrap_or_else(|e| panic!("copy {}: {e}", src.display()));
    }
}
