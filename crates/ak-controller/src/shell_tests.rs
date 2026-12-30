//! shell 的测试：终端那一头（`shell.rs`）加上执行和内置命令（`shell_exec.rs`、`shell_builtin.rs`）。
use super::*;
use crate::storage::{Mount, VolSource, Volume};

/// 一个 Pod：/data 是 emptyDir（在控制面上），/host 是 hostPath（在节点上）；没有节点。
fn state() -> Shared {
    let st: Shared = std::sync::Arc::new(std::sync::Mutex::new(crate::state::State::default()));
    let vol = |n: &str, source| Volume {
        name: n.into(),
        source,
    };
    let mnt = |n: &str, p: &str| Mount {
        volume: n.into(),
        path: p.into(),
        read_only: false,
    };
    st.lock()
        .unwrap()
        .create_pod(
            crate::state::Meta {
                name: "p".into(),
                namespace: "default".into(),
                ..Default::default()
            },
            crate::state::TaskSpec {
                src: "\"up\" emit".into(),
                fuel: 10,
                volumes: vec![
                    vol("d", VolSource::EmptyDir { size_limit: None }),
                    vol(
                        "h",
                        VolSource::HostPath {
                            path: "/tmp/h".into(),
                        },
                    ),
                ],
                mounts: vec![mnt("d", "/data"), mnt("h", "/host")],
                ..Default::default()
            },
        )
        .unwrap();
    st
}

/// 一个会话：按行喂输入，等它空下来，拿回写到终端的东西（提示符写成 `$ `，PS2 是 `> `）。
struct T {
    sh: Sh,
    pty: Pty,
}

impl T {
    fn new(st: &Shared) -> T {
        T::with(st, true)
    }

    fn with(st: &Shared, tty: bool) -> T {
        let sh = Sh::new(st, "default", "p", tty, false);
        {
            let mut g = sh.g.lock().unwrap();
            g.cwd = "/data".into();
            g.set("PWD", "/data").unwrap();
        }
        T {
            sh,
            pty: Pty::new(),
        }
    }

    fn out(&mut self) -> String {
        let mut o: String = std::mem::take(&mut self.sh.out)
            .into_iter()
            .map(|o| match o {
                Out::Fg(t, _) | Out::Err(t) | Out::Bg(t, _) => t,
            })
            .collect();
        for c in ["31", "32"] {
            for d in ["/data/sub", "/data", "/"] {
                o = o.replace(&format!("\x1b[1;{c}mp\x1b[0m:\x1b[1;34m{d}\x1b[0m$ "), "$ ");
            }
        }
        o
    }

    fn idle(&self) -> bool {
        self.sh.fg.is_none() && self.sh.items.is_empty() && !self.sh.ctx.has_line()
    }

    /// 推，直到 shell 空下来（前台没有作业、这一行跑完了）或者超时。
    fn settle(&mut self, max: Duration) -> String {
        let t = Instant::now();
        loop {
            self.sh.pump(&["one".into(), "two".into()]);
            if self.idle() || self.sh.exit.is_some() || t.elapsed() > max {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.out()
    }

    /// 跑一行，返回写到终端的东西。
    fn line(&mut self, l: &str) -> String {
        self.sh.line(l.into());
        self.settle(Duration::from_secs(10))
    }

    /// 喂一行，不等。
    fn send(&mut self, l: &str) {
        self.sh.line(l.into());
        self.sh.pump(&[]);
    }

    /// 推一会儿。
    fn tick(&mut self, d: Duration) -> String {
        let t = Instant::now();
        loop {
            self.sh.pump(&[]);
            if t.elapsed() >= d {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.out()
    }

    /// 推，直到输出里有 `want`。
    fn until(&mut self, want: &str) -> String {
        let t = Instant::now();
        let mut all = String::new();
        while t.elapsed() < Duration::from_secs(10) {
            all.push_str(&self.tick(Duration::from_millis(5)));
            if all.contains(want) {
                return all;
            }
        }
        panic!("no {want:?} in {all:?}");
    }

    fn var(&self, k: &str) -> String {
        self.sh.g.lock().unwrap().get(k).unwrap_or("").to_string()
    }

    fn cwd(&self) -> String {
        self.sh.g.lock().unwrap().cwd.clone()
    }

    fn suspend(&mut self) {
        let mut echo = Vec::new();
        self.sh.suspend(&mut self.pty, &mut echo);
    }

    fn jobs(&self) -> usize {
        self.sh.ctx.jobs.lock().unwrap().map.len()
    }
}

impl Drop for T {
    fn drop(&mut self) {
        self.sh.kill_all();
    }
}

#[test]
fn paths_and_builtins() {
    use crate::shell_exec::resolve;
    assert_eq!(resolve("/a/b", "../c/./d"), "/a/c/d");
    assert_eq!(resolve("/a", "/x"), "/x");
    assert_eq!(resolve("/", ".."), "/");
    let st = state();
    let mut t = T::new(&st);
    // 根目录下面是卷的挂载点；没挂卷的目录直接说没有
    assert_eq!(t.line("ls /"), "data/\nhost/\n$ ");
    assert!(t
        .line("ls /etc")
        .contains("ls: /etc: no volume is mounted here"));
    assert_eq!(t.sh.status, 1);
    // 控制面上的卷：直接读写
    assert_eq!(
        t.line("echo hi > f; echo \"more  text\" >> f; cat f"),
        "hi\nmore  text\n$ "
    );
    assert_eq!(
        t.line("cat f | tee g | wc -l; cat g | head -n 1"),
        "2\nhi\n$ "
    );
    assert_eq!(t.line("ls"), "f\ng\n$ ");
    assert_eq!(t.line("grep -n more < f"), "2:more  text\n$ ");
    assert_eq!(t.line("echo new >> new; cat new"), "new\n$ ");
    assert_eq!(t.line("rm f new; ls"), "g\n$ ");
    assert!(t.line("cat f").contains("cat: /data/f: no such file"));
    assert!(t.line("wc -l < f && echo no").contains("no such file"));
    assert_eq!(t.sh.status, 1);
    assert!(t
        .line("echo x > /nowhere/f")
        .contains("no volume is mounted"));
    // 节点本地磁盘上的卷：交给 AgentScript 到节点上做（这里没有节点，起不来）
    assert!(t.line("cat /host/a").contains("pod has no node"));
    assert!(t.line("echo x > /host/a").contains("pod has no node"));
    // 别的内置命令
    assert_eq!(t.line("cd .."), "$ ");
    assert_eq!(t.cwd(), "/");
    assert_eq!(t.line("pwd; cd /x/y; cd -"), "/\n/\n$ ");
    assert_eq!(t.line("history | tail -n 1"), "    2  two\n$ ");
    assert_eq!(t.line("  # comment"), "$ ");
    assert_eq!(t.line("echo 'a  b' | wc -c"), "5\n$ ");
    assert!(t.line("echo a | | b").contains("syntax error"));
    assert_eq!(t.sh.status, 2);
    assert!(t.sh.prompt().contains("p\x1b[0m:\x1b[1;34m/"));
    assert_eq!(t.line("clear"), "\x1b[H\x1b[2J$ ");
    assert_eq!(
        t.line("hostname; whoami"),
        "p\nsystem:serviceaccount:default:default\n$ "
    );
    // exit 的退出码；不带参数时是 $?
    t.line("false; exit");
    assert_eq!(t.sh.exit, Some(1));
}

#[test]
fn expansions_test_and_printf() {
    let st = state();
    let mut t = T::new(&st);
    assert_eq!(
        t.line("F=report.tar.gz; N=4; echo ${F%%.*} ${F#*.} ${#F} ${U:-none} ${N:+set} $((N * 3 + 1)) ${F:0:6}"),
        "report tar.gz 13 none set 13 report\n$ "
    );
    assert_eq!(
        t.line("[ $N -gt 3 ] && echo big; test -z \"$U\" || echo no; [ a = b ]; echo $?"),
        "big\n1\n$ "
    );
    assert_eq!(
        t.line("printf '%s=%03d\\n' a 7 b 42 | cat"),
        "a=007\nb=042\n$ "
    );
    // ${X:?}：报错，这一行剩下的不跑
    assert_eq!(
        t.line("echo ${U:?is required}; echo after"),
        "sh: U: is required\n$ "
    );
    assert_eq!(t.sh.status, 1);
    assert!(t
        .line("echo $((1 / 0)); echo after")
        .contains("division by 0"));
    assert_eq!(t.line("HOME=/data; echo ~ ~/x '~'"), "/data /data/x ~\n$ ");
    assert_eq!(t.line("[ 1 -lt 2"), "[: missing `]'\n$ ");
    // 会赋值的 ${X:=}、替换 ${X/a/b}、${X//a/b}
    assert_eq!(
        t.line("echo ${D:=dflt} $D; P=a-b-c; echo ${P/-/+} ${P//-/+} ${P/#a/A} ${P/%c/C}"),
        "dflt dflt\na+b-c a+b+c A-b-c a-b-C\n$ "
    );
    // 算术里的赋值运算符
    assert_eq!(
        t.line("i=5; : $((i += 3)) $((j = i * 2)); echo $i $j $((i++)) $i $((--i)) $((i <<= 1)) $(( i > 10 ? 1 : 0 ))"),
        "8 16 8 9 8 16 1\n$ "
    );
    assert_eq!(
        t.line("(( k = 7 % 4 )); echo $k; (( 0 )); echo $?"),
        "3\n1\n$ "
    );
}

#[test]
fn lists_variables_and_pipes() {
    let st = state();
    let mut t = T::new(&st);
    assert_eq!(
        t.line("true && echo yes || echo no; false && echo yes || echo no"),
        "yes\nno\n$ "
    );
    assert_eq!(t.line("false; echo $?; ! false; echo $?"), "1\n0\n$ ");
    assert_eq!(t.line("false || echo \"or $?\" && echo $?"), "or 1\n0\n$ ");
    assert_eq!(
        t.line("X='a  b'; echo $X \"$X\" '$X' ${X}c; Y=$X; echo \"[$Y]\""),
        "a b a  b $X a bc\n[a  b]\n$ "
    );
    // 变量在跑到这条命令时才展开
    assert_eq!(t.line("N=1; echo $N; N=2; echo $N"), "1\n2\n$ ");
    // export / env / unset：只有 export 的进 env，传给 AgentScript 的是改过的
    t.line("export GREETING=hi Z; LOCAL=1");
    let env = t.line("env");
    assert!(
        env.contains("GREETING=hi\n") && env.contains("POD_NAME=p\n") && !env.contains("LOCAL"),
        "{env}"
    );
    let e = t.sh.g.lock().unwrap().export_env();
    assert!(e.contains(&("GREETING".into(), "hi".into())) && e.contains(&("Z".into(), "".into())));
    assert!(!e.iter().any(|(k, _)| k == "POD_NAME" || k == "LOCAL"));
    t.line("export X='two words'");
    assert_eq!(t.var("X"), "two words");
    t.line("unset POD_NAME GREETING");
    assert!(t
        .sh
        .g
        .lock()
        .unwrap()
        .export_env()
        .contains(&("POD_NAME".into(), String::new())));
    assert!(t.line("set").contains("LOCAL=1\n"));
    assert_eq!(t.line("export -p | grep Z"), "export Z=''\n$ ");
    // 管道里的内置命令
    assert_eq!(
        t.line("echo -n 'b\na\nb\nc' | sort | uniq -c | sort -rn | head -n 1"),
        "      2 b\n$ "
    );
    assert_eq!(t.line("echo x | grep -c y; echo $?"), "0\n1\n$ ");
    assert_eq!(t.line("echo Abc | grep -i '^a.c$'"), "Abc\n$ ");
    assert_eq!(t.line("echo one two | wc"), "      1       2       8\n$ ");
    // 管道和子 shell 里的 cd、赋值不改会话
    t.line("cd / | true; Q=1 | true; (cd /; R=2)");
    assert_eq!(
        (t.cwd(), t.var("Q"), t.var("R")),
        ("/data".into(), "".into(), "".into())
    );
    // 重定向到 /dev/null
    assert_eq!(t.line("echo hidden > /dev/null; cat < /dev/null"), "$ ");
    // 管道的退出码：最后一段的；pipefail 时最后一个不是 0 的
    assert_eq!(
        t.line("false | true; echo $?; set -o pipefail; false | true; echo $?"),
        "0\n1\n$ "
    );
}

#[test]
fn commands_substitution_subshells_and_globs() {
    let st = state();
    let mut t = T::new(&st);
    t.line("echo 1 > a.txt; echo 2 > b.txt; echo 3 > c.log; echo 4 > sub/d.txt");
    assert_eq!(t.line("echo *.txt"), "a.txt b.txt\n$ ");
    assert_eq!(t.line("echo ?.* | wc -w"), "3\n$ ");
    assert_eq!(
        t.line("echo [ab].txt; echo sub/*; echo /data/*.log"),
        "a.txt b.txt\nsub/d.txt\n/data/c.log\n$ "
    );
    // 没匹配上的照原样，引号里的不展开
    assert_eq!(t.line("echo *.none '*.txt' \"*\""), "*.none *.txt *\n$ ");
    assert_eq!(t.line("for f in *.txt; do cat $f; done"), "1\n2\n$ ");
    // $( ) 和反引号，嵌套
    assert_eq!(
        t.line("n=$(ls *.txt | wc -l); echo \"n=$n\" `echo back` $(echo $(echo nested))"),
        "n=2 back nested\n$ "
    );
    assert_eq!(t.line("x=$(false); echo $?"), "1\n$ ");
    // 子 shell 和 { }
    assert_eq!(
        t.line("(echo in; exit 3); echo $?; { echo g1; echo g2; } | wc -l"),
        "in\n3\n2\n$ "
    );
    assert_eq!(t.line("v=out; (v=in; echo $v); echo $v"), "in\nout\n$ ");
}

#[test]
fn control_flow_and_functions() {
    let st = state();
    let mut t = T::new(&st);
    assert_eq!(
        t.line("for x in 3 1 2; do if [ $x -gt 2 ]; then echo big $x; elif [ $x = 1 ]; then echo one; else echo other $x; fi; done"),
        "big 3\none\nother 2\n$ "
    );
    assert_eq!(
        t.line("i=0; while [ $i -lt 3 ]; do i=$((i+1)); echo $i; done"),
        "1\n2\n3\n$ "
    );
    assert_eq!(
        t.line("i=0; until [ $i -ge 2 ]; do i=$((i+1)); done; echo $i"),
        "2\n$ "
    );
    assert_eq!(
        t.line("for i in 1 2 3 4 5; do [ $i = 2 ] && continue; [ $i = 4 ] && break; echo $i; done"),
        "1\n3\n$ "
    );
    assert_eq!(
        t.line("for i in a b; do for j in 1 2; do [ $j = 2 ] && continue 2; echo $i$j; done; done"),
        "a1\nb1\n$ "
    );
    assert_eq!(
        t.line("for ((i = 0; i < 3; i++)); do echo -n $i; done; echo"),
        "012\n$ "
    );
    assert_eq!(
        t.line("for w in x.txt y.log Z; do case $w in *.txt) echo text;; *.log|*.out) echo log;; [A-Z]) echo upper;; *) echo other;; esac; done"),
        "text\nlog\nupper\n$ "
    );
    // 函数、参数、local、return
    t.line("greet() { local who=${1:-world}; echo \"hi $who ($#)\"; return 3; }");
    assert_eq!(
        t.line("greet; echo $?; greet bob x; echo \"[$who]\""),
        "hi world (0)\n3\nhi bob (2)\n[]\n$ "
    );
    assert_eq!(
        t.line("function add { echo $(( $1 + $2 )); }; add 2 5"),
        "7\n$ "
    );
    assert_eq!(t.line("fact() { if [ $1 -le 1 ]; then echo 1; else echo $(( $1 * $(fact $(( $1 - 1 ))) )); fi; }; fact 5"), "120\n$ ");
    // 函数在管道里
    assert_eq!(t.line("up() { tr a-z A-Z; }; echo abc | up"), "ABC\n$ ");
    // [[ ]]
    assert_eq!(
        t.line("s=hello.txt; [[ $s == *.txt && -n $s ]] && echo glob; [[ $s =~ ^h(el)lo ]] && echo re; [[ a < b ]] && echo lt; [[ ! -z $s || x ]] && echo or"),
        "glob\nre\nlt\nor\n$ "
    );
    // set -- 改会话的位置参数
    assert_eq!(t.line("set -- a 'b c'; echo $# $2"), "2 b c\n$ ");
    assert_eq!(t.line("echo $1; shift; echo $1 $#"), "a\nb c 1\n$ ");
}

#[test]
fn continuation_prompts_here_docs_and_read() {
    let st = state();
    let mut t = T::new(&st);
    // 没写完的输入出 PS2
    assert_eq!(t.line("if true"), "> ");
    assert_eq!(t.line("then echo yes"), "> ");
    assert_eq!(t.line("fi"), "yes\n$ ");
    assert_eq!(t.line("echo 'two"), "> ");
    assert_eq!(t.line("lines'"), "two\nlines\n$ ");
    assert_eq!(t.line("echo a |"), "> ");
    assert_eq!(t.line("tr a b"), "b\n$ ");
    assert_eq!(t.line("for i in 1 2; do"), "> ");
    assert_eq!(t.line("echo $i"), "> ");
    assert_eq!(t.line("done"), "1\n2\n$ ");
    // Ctrl-C 放弃没写完的
    assert_eq!(t.line("while true; do"), "> ");
    t.sh.interrupt();
    assert_eq!(t.settle(Duration::from_secs(1)), "$ ");
    // here-doc：展开、加引号的分隔符不展开、<<- 去掉 tab
    t.line("N=5");
    assert_eq!(t.line("cat <<EOF"), "> ");
    t.line("n=$N $((N+1))");
    assert_eq!(t.line("EOF"), "n=5 6\n$ ");
    t.line("cat <<'END' | wc -l");
    t.line("$N not expanded");
    t.line("second");
    assert_eq!(t.line("END"), "2\n$ ");
    t.line("cat <<-X");
    t.line("\t\tindented $N");
    assert_eq!(t.line("\tX"), "indented 5\n$ ");
    // here-string
    assert_eq!(t.line("tr a-z A-Z <<< \"up $N\""), "UP 5\n$ ");
    // read：从管道、here-string，-r，IFS，从终端
    assert_eq!(
        t.line("echo 'x y z' | { read a b; echo \"$b|$a\"; }"),
        "y z|x\n$ "
    );
    assert_eq!(
        t.line("IFS=: read -r u p rest <<< 'root:x:0:0'; echo $u $p $rest"),
        "root x 0:0\n$ "
    );
    assert_eq!(
        t.line("read -r raw <<< 'a\\tb'; echo \"$raw\""),
        "a\\tb\n$ "
    );
    assert_eq!(
        t.line("printf 'l1\\nl2\\n' | while read l; do echo \"<$l>\"; done"),
        "<l1>\n<l2>\n$ "
    );
    t.send("read -p 'name? ' who; echo \"hello $who\"");
    assert_eq!(t.until("name? "), "name? ");
    t.send("pat");
    assert_eq!(t.until("$ "), "hello pat\n$ ");
    // 提前敲的行给读终端的命令
    t.sh.line("read v; echo got $v".into());
    t.sh.line("early".into());
    assert_eq!(t.settle(Duration::from_secs(5)), "got early\n$ ");
    // Ctrl-D：read 读到结束
    t.send("read v; echo $?");
    t.tick(Duration::from_millis(20));
    t.sh.eof_key();
    assert_eq!(t.until("$ "), "1\n$ ");
}

#[test]
fn redirections_stderr_and_traps() {
    let st = state();
    let mut t = T::new(&st);
    // 2> 单独的标准错误；2>&1 合到管道里；n> 和 >&n
    assert_eq!(
        t.line("cat nope 2> err.txt; echo $?; cat err.txt"),
        "1\ncat: /data/nope: no such file\n$ "
    );
    assert_eq!(t.line("cat nope 2>&1 | wc -l"), "1\n$ ");
    assert_eq!(
        t.line("cat nope | wc -l"),
        "cat: /data/nope: no such file\n0\n$ "
    );
    assert_eq!(t.line("{ echo out; echo err >&2; } 2>/dev/null"), "out\n$ ");
    assert_eq!(
        t.line("{ echo out; echo err >&2; } >o.txt 2>e.txt; cat o.txt e.txt"),
        "out\nerr\n$ "
    );
    assert_eq!(t.line("echo three 3>f3.txt >&3; cat f3.txt"), "three\n$ ");
    assert_eq!(
        t.line("echo x &> both.txt; cat both.txt; echo y >> both.txt; wc -l < both.txt"),
        "x\n2\n$ "
    );
    // set -o noclobber 和 >|
    assert!(t
        .line("set -C; echo z > both.txt")
        .contains("cannot overwrite existing file"));
    assert_eq!(t.line("echo z >| both.txt; set +C; cat both.txt"), "z\n$ ");
    // set -e / -u / -x（在子 shell 里，不让会话退出）
    assert_eq!(
        t.line("(set -e; echo a; false; echo b); echo $?"),
        "a\n1\n$ "
    );
    assert_eq!(
        t.line("(set -e; false || echo ok; if false; then :; fi; echo c)"),
        "ok\nc\n$ "
    );
    assert_eq!(
        t.line("(set -u; echo $NOPE; echo after)"),
        "sh: NOPE: unbound variable\n$ "
    );
    assert_eq!(t.line("(set -x; Y=1; echo $Y)"), "+ Y=1\n+ echo 1\n1\n$ ");
    // trap：子 shell 结束时的 EXIT，INT
    assert_eq!(t.line("(trap 'echo bye' EXIT; echo body)"), "body\nbye\n$ ");
    assert_eq!(
        t.line("trap 'echo caught' INT; trap -p INT"),
        "trap -- 'echo caught' INT\n$ "
    );
    t.send("sleep 5; echo after-sleep");
    t.tick(Duration::from_millis(30));
    t.sh.interrupt();
    assert_eq!(t.until("$ "), "caught\nafter-sleep\n$ ");
    t.line("trap - INT");
    // source 和 $0 / 参数
    t.line("printf 'echo sourced $1\\nS=1\\n' > lib.sh");
    assert_eq!(t.line(". ./lib.sh arg; echo S=$S"), "sourced arg\nS=1\n$ ");
    assert_eq!(
        t.line("sh -c 'echo $0 $1 $#; exit 4' zero one; echo $?"),
        "zero one 1\n4\n$ "
    );
    assert_eq!(t.line("sh lib.sh x; echo S2=$S"), "sourced x\nS2=1\n$ ");
    // 会话的 EXIT trap 在退出时跑
    t.line("trap 'echo session-bye' EXIT");
    assert_eq!(t.line("exit 6"), "session-bye\n");
    assert_eq!(t.sh.exit, Some(6));
}

#[test]
fn concurrent_pipelines() {
    let st = state();
    let mut t = T::new(&st);
    // yes | head：各段同时跑，读的一方不要了写的一方停下
    assert_eq!(t.line("yes | head -n 3"), "y\ny\ny\n$ ");
    assert_eq!(t.line("yes abc | head -n 2 | tr a-z A-Z"), "ABC\nABC\n$ ");
    assert_eq!(t.line("seq 1 100000 | grep -c 7"), "40951\n$ ");
    // 退出码 141（SIGPIPE）
    assert_eq!(
        t.line("set -o pipefail; yes | head -n 1 >/dev/null; echo $?; set +o pipefail"),
        "141\n$ "
    );
    // 不会结束的内置命令：Ctrl-C 停得下来，Ctrl-Z 挂起、kill 停掉
    t.send("yes > /dev/null");
    t.tick(Duration::from_millis(20));
    t.sh.interrupt();
    assert_eq!(t.settle(Duration::from_secs(2)), "$ ");
    assert_eq!(t.sh.status, 130);
    t.send("yes | cat > /dev/null");
    t.tick(Duration::from_millis(20));
    t.suspend();
    assert_eq!(
        t.settle(Duration::from_secs(2)),
        "[1]+  Stopped                 yes | cat > /dev/null\n$ "
    );
    let o = t.line("kill %1") + &t.line("");
    assert!(o.contains("Terminated"), "{o}");
    // while read 一边读一边写
    assert_eq!(
        t.line("seq 3 | while read n; do echo $((n * n)); done | sort -rn | head -n 1"),
        "9\n$ "
    );
}

#[test]
fn background_jobs_and_job_control() {
    let st = state();
    let mut t = T::new(&st);
    // 后台作业：作业号和“进程号”，jobs 列出来
    assert_eq!(t.line("sleep 30 &"), "[1] 1001\n$ ");
    assert_eq!(t.line("echo $!"), "1001\n$ ");
    assert_eq!(t.line("sleep 0.05 && echo bg-done &"), "[2] 1003\n$ ");
    let o = t.line("jobs");
    assert!(
        o.contains("[1]-  Running                 sleep 30 &\n"),
        "{o}"
    );
    assert!(
        o.contains("[2]+  Running                 sleep 0.05 && echo bg-done &\n"),
        "{o}"
    );
    // 第二个作业跑完了：输出插在上方，下一个提示符之前报告 Done
    assert_eq!(t.until("bg-done"), "bg-done\n");
    let o = t.line("true");
    assert_eq!(
        o,
        "[2]+  Done                    sleep 0.05 && echo bg-done\n$ "
    );
    assert!(!t.line("jobs").contains("[2]"));
    // kill %1：下一个提示符之前报告 Terminated
    let o = t.line("kill %1; echo sent");
    assert!(o.starts_with("sent\n"), "{o}");
    let o = o + &t.line("");
    assert!(
        o.contains("[1]+  Terminated              sleep 30\n"),
        "{o}"
    );
    assert_eq!(t.jobs(), 0);
    assert!(t.line("fg").contains("fg: no current job"));
    assert!(t.line("kill %7").contains("kill: %7: no such job"));
    // Ctrl-Z 挂起前台作业，bg 让它在后台接着跑，fg 拿回前台，Ctrl-C 停掉
    t.send("sleep 30 && echo after");
    t.tick(Duration::from_millis(20));
    assert!(t.sh.fg.is_some());
    t.suspend();
    assert_eq!(
        t.settle(Duration::from_secs(1)),
        "[1]+  Stopped                 sleep 30 && echo after\n$ "
    );
    assert_eq!(t.sh.status, 148);
    assert!(t.line("jobs").contains("[1]+  Stopped"));
    // 有挂起的作业时第一次 exit 只是警告
    assert!(t.line("exit").contains("There are stopped jobs."));
    assert!(t.sh.exit.is_none());
    assert_eq!(t.line("bg %1"), "[1]+ sleep 30 && echo after &\n$ ");
    assert!(t.line("jobs").contains("Running"));
    t.send("fg");
    assert_eq!(
        t.tick(Duration::from_millis(30)),
        "sleep 30 && echo after\n"
    );
    assert!(t.sh.fg.is_some());
    t.sh.interrupt();
    assert_eq!(t.settle(Duration::from_secs(2)), "$ ");
    assert_eq!(t.sh.status, 130);
    assert_eq!(t.jobs(), 0);
    // fg 一个挂起的 sleep：剩下的时间接着睡，然后跑与或链剩下的
    t.send("sleep 0.1 && echo woke");
    t.tick(Duration::from_millis(10));
    t.suspend();
    t.settle(Duration::from_secs(1));
    assert_eq!(
        t.tick(Duration::from_millis(200)),
        "",
        "a stopped sleep does not finish"
    );
    t.send("fg %1");
    assert!(t
        .until("\nwoke\n")
        .starts_with("sleep 0.1 && echo woke\nwoke\n"));
    t.settle(Duration::from_secs(2));
    // wait 等后台作业
    t.line("sleep 0.05 &");
    let o = t.line("wait %1; echo waited $?");
    assert!(o.starts_with("waited 0\n[1]+  Done"), "{o:?}");
    // Ctrl-Z 对 wait 不起作用，Ctrl-C 停掉 wait 本身、不停后台作业
    t.line("sleep 30 &");
    t.send("wait");
    t.tick(Duration::from_millis(20));
    t.suspend();
    assert!(t.sh.fg.is_some());
    t.sh.interrupt();
    t.settle(Duration::from_secs(2));
    assert_eq!(t.sh.status, 130);
    assert!(t.line("jobs").contains("Running"));
    // kill -STOP / -CONT / -9
    let o = t.line("kill -STOP %1");
    let o = o + &t.line("");
    assert!(o.contains("[1]+  Stopped                 sleep 30"), "{o}");
    t.line("kill -s CONT %+");
    let pid = t.line("echo $!").trim_end_matches("\n$ ").to_string();
    let o = t.line("jobs -l");
    assert!(o.starts_with(&format!("[1]+ {pid} Running")), "{o}");
    let o = t.line("kill -9 $!");
    let o = o + &t.line("");
    assert!(
        o.contains("[1]+  Killed                  sleep 30"),
        "{o:?}"
    );
    assert_eq!(t.jobs(), 0);
    // disown：会话结束时不停掉；nohup 的输出写到 nohup.out
    t.line("sleep 30 &");
    t.line("disown");
    assert_eq!(t.line("jobs"), "$ ");
    assert!(t
        .line("nohup echo kept")
        .contains("appending output to 'nohup.out'"));
    assert_eq!(t.line("cat nohup.out"), "kept\n$ ");
}

#[test]
fn piped_session() {
    let st = state();
    let mut t = T::with(&st, false);
    // 没有提示符；read 读下一行输入
    t.sh.line("read x".into());
    t.sh.line("piped-data".into());
    t.sh.line("echo \"x=$x\"; echo err >&2".into());
    t.sh.line("if true; then".into());
    t.sh.line("  echo multi".into());
    t.sh.line("fi".into());
    t.sh.set_eof();
    let o = t.settle(Duration::from_secs(5));
    assert_eq!(o, "x=piped-data\nerr\nmulti\n");
    // 标准错误单独送（不带 -t 时走 stderr 通道）
    t.sh.line("echo out; echo bad >&2".into());
    t.settle(Duration::from_secs(5));
    // 上面已经拿走了；再跑一次看分开的
    t.sh.line("echo o2; echo e2 >&2".into());
    t.sh.pump(&[]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while t.sh.fg.is_some() || !t.sh.items.is_empty() {
        t.sh.pump(&[]);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let outs = std::mem::take(&mut t.sh.out);
    assert!(outs.contains(&Out::Fg("o2\n".into(), None)), "{outs:?}");
    assert!(outs.contains(&Out::Err("e2\n".into())), "{outs:?}");
    // 没写完的输入在输入结束时报错，退出码 2
    t.sh.line("while true; do".into());
    let o = t.settle(Duration::from_secs(1));
    assert!(o.contains("unexpected end of file"), "{o}");
    assert_eq!(t.sh.exit, Some(2));
}

#[test]
fn errors_go_to_stderr_not_into_pipes() {
    let st = state();
    let mut t = T::new(&st);
    t.sh.line("cat missing | wc -l".into());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        t.sh.pump(&[]);
        if t.idle() {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let outs = std::mem::take(&mut t.sh.out);
    assert!(
        outs.contains(&Out::Err("cat: /data/missing: no such file\n".into())),
        "{outs:?}"
    );
    assert!(outs.contains(&Out::Fg("0\n".into(), None)), "{outs:?}");
}

#[test]
fn terminal_readers_and_scripts() {
    let st = state();
    let mut t = T::new(&st);
    // cat 读终端到 Ctrl-D；提前敲的行先给它
    t.send("cat | tr a-z A-Z");
    t.sh.line("one".into());
    t.sh.line("two".into());
    let mut o = t.tick(Duration::from_millis(30));
    t.sh.eof_key();
    o += &t.until("$ ");
    assert_eq!(o, "ONE\nTWO\n$ ");
    // 没人读的提前敲的行当下一条命令，在提示符后面再显示一次
    t.send("sleep 0.05");
    t.sh.line("echo typed-ahead".into());
    assert_eq!(
        t.until("typed-ahead\n$ "),
        "$ echo typed-ahead\ntyped-ahead\n$ "
    );
    // 命令行上给的脚本（`kubectl exec POD -- sh -c …`）：没有提示符，跑完退出，退出码是脚本的
    let mut s = Sh::new(&st, "default", "p", false, true);
    s.items = s
        .parse("sh -c 'echo \"$0:$1\"; read l; echo \"l=$l\"; exit 5' zero one")
        .unwrap()
        .into();
    s.ctx.push_line(Some("data\n".into()));
    s.set_eof();
    let deadline = Instant::now() + Duration::from_secs(5);
    while s.exit.is_none() {
        s.pump(&[]);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let o: Vec<Out> = std::mem::take(&mut s.out);
    assert_eq!(
        o,
        vec![
            Out::Fg("zero:one\n".into(), None),
            Out::Fg("l=data\n".into(), None)
        ]
    );
    assert_eq!(s.exit, Some(5));
    s.kill_all();
}
