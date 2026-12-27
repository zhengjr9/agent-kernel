// oci-test.sh 用的 Rust 程序（标准库，静态 PIE）：rustc -O -C target-feature=+crt-static -C strip=symbols rhello.rs
// 打印参数、APP_ 开头的环境变量、读一个文件（参数里有 `cat=路径` 时），参数 `exit=N` 时以 N 退出。
use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    println!("rust hello {:?}", args);
    let mut vars: Vec<(String, String)> = std::env::vars().filter(|(k, _)| k.starts_with("APP_")).collect();
    vars.sort();
    for (k, v) in vars {
        println!("{k}={v}");
    }
    let mut code = 0;
    for a in &args {
        if let Some(p) = a.strip_prefix("cat=") {
            match std::fs::read_to_string(p) {
                Ok(s) => print!("{p}: {s}"),
                Err(e) => println!("{p}: error: {e}"),
            }
        }
        if let Some(n) = a.strip_prefix("exit=") {
            code = n.parse().unwrap_or(1);
        }
    }
    let v: Vec<u64> = (1..=100_000).collect();
    println!("sum {}", v.iter().sum::<u64>());
    std::io::stdout().flush().unwrap();
    std::process::exit(code);
}
