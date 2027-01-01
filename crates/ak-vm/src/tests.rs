//! 虚拟机的单元测试。
use super::*;
use alloc::vec;
use alloc::vec::Vec;

fn out(src: &str) -> String {
    let e = eval(src, &[], vec![], &Limits::default(), &mut NoHost);
    assert!(e.result.is_ok(), "{:?}", e.result);
    e.out
}

#[test]
fn arithmetic_and_words() {
    assert_eq!(out("1 2 + ."), "3 ");
    assert_eq!(out(": sq dup * ; 7 sq ."), "49 ");
    assert_eq!(out("10 3 mod . 10 3 / ."), "1 3 ");
}

#[test]
fn control_flow() {
    assert_eq!(out("5 0 do i . loop"), "0 1 2 3 4 ");
    assert_eq!(out("0 0 do i . loop \"x\" emit"), "x");
    assert_eq!(out("1 if \"y\" else \"n\" then emit"), "y");
    assert_eq!(out("0 if \"y\" else \"n\" then emit"), "n");
    assert_eq!(out("3 begin dup . 1 - dup 0 = until drop"), "3 2 1 ");
    assert_eq!(out("3 0 do 2 0 do i . loop loop"), "0 1 0 1 0 1 ");
}

#[test]
fn recursion() {
    assert_eq!(
        out(": fact dup 1 > if dup 1 - recurse * then ; 10 fact ."),
        "3628800 "
    );
}

#[test]
fn strings_and_comments() {
    assert_eq!(
        out("\"a\" \"b\" cat 1 cat emit ( comment ) \\ line\n cr"),
        "ab1\n"
    );
    assert_eq!(out("\"héllo\" len ."), "5 ");
    assert_eq!(out("\" 41\" num 1 + ."), "42 ");
}

#[test]
fn memory_limit() {
    let p = compile("0 1000 0 do \"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\" loop", &[]).unwrap();
    let lim = Limits {
        max_mem: 4096,
        ..Limits::default()
    };
    let e = run(&p, vec![], &lim, &mut NoHost);
    assert_eq!(e.result, Err(OOM.into()));
    // 同一个程序不设上限时只受栈深限制
    let p = compile("0 100 0 do \"xx\" drop loop", &[]).unwrap();
    assert!(run(&p, vec![], &lim, &mut NoHost).result.is_ok());
}

#[test]
fn sandbox_limits() {
    let lim = Limits {
        fuel: 1000,
        ..Limits::default()
    };
    let e = eval("begin 0 until", &[], vec![], &lim, &mut NoHost);
    assert_eq!(e.result, Err("out of fuel".into()));
    let e = eval(
        ": f recurse ; f",
        &[],
        vec![],
        &Limits::default(),
        &mut NoHost,
    );
    assert_eq!(e.result, Err("call depth exceeded".into()));
    let e = eval("1 0 /", &[], vec![], &Limits::default(), &mut NoHost);
    assert_eq!(e.result, Err("division by zero".into()));
    let e = eval("drop", &[], vec![], &Limits::default(), &mut NoHost);
    assert_eq!(e.result, Err("stack underflow".into()));
}

#[test]
fn capabilities_checked_at_compile_time() {
    let e = eval("\"hi\" ask .", &[], vec![], &Limits::default(), &mut NoHost);
    assert!(e.result.unwrap_err().contains("capability denied"));
    let p = compile("\"k\" \"v\" kv! \"q\" ask drop", &["kv", "ask"]).unwrap();
    assert_eq!(p.uses, vec!["ask", "kv"]);
}

struct Echo;
impl Host for Echo {
    fn call(&mut self, t: Tool, a: Vec<Value>) -> Result<Option<Value>, String> {
        match t {
            Tool::Ask => Ok(Some(Value::Str(format!("re:{}", a[0])))),
            Tool::Node => Ok(Some(Value::Str("n1".into()))),
            _ => Ok(None),
        }
    }
}

#[test]
fn tools_and_hook_verdict() {
    let e = eval(
        "node \": \" cat \"x\" ask cat emit",
        &["ask"],
        vec![],
        &Limits::default(),
        &mut Echo,
    );
    assert_eq!(e.out, "n1: re:x");
    // Hook：事件内容作为初始栈，栈顶为真放行
    let deny = eval(
        "\"rm\" = not",
        &[],
        vec![Value::Str("rm".into())],
        &Limits::default(),
        &mut NoHost,
    );
    assert!(!deny.allows());
    let allow = eval(
        "\"rm\" = not",
        &[],
        vec![Value::Str("ls".into())],
        &Limits::default(),
        &mut NoHost,
    );
    assert!(allow.allows());
}

#[test]
fn compile_errors() {
    assert!(compile("if", &[]).is_err());
    assert!(compile(": x", &[]).is_err());
    assert!(compile("then", &[]).is_err());
    assert!(compile("frobnicate", &[]).is_err());
    assert!(compile("\"open", &[]).is_err());
}

fn err(src: &str) -> String {
    let e = eval(src, &[], vec![], &Limits::default(), &mut NoHost);
    e.result.unwrap_err()
}

#[test]
fn floats() {
    assert_eq!(out("1.5 2 * ."), "3.0 ");
    assert_eq!(out("7 2 / . 7 2.0 / ."), "3 3.5 ");
    assert_eq!(out("0.1 0.2 + 0.3 - 0.001 < ."), "1 ");
    assert_eq!(
        out("2.5 floor . 2.5 ceil . 2.5 round . -2.5 floor ."),
        "2 3 3 -3 "
    );
    assert_eq!(out("16 sqrt . 2 10 pow . 2.0 -1 pow ."), "4.0 1024 0.5 ");
    assert_eq!(
        out("\"3.25\" num . \"42\" float . 9.9 int . 1 1.0 = ."),
        "3.25 42.0 9 1 "
    );
    assert_eq!(out("1e20 . 5.5 7.25 mod ."), "1e20 5.5 ");
    assert_eq!(
        out("3 type . 3.0 type . \"x\" type . [ ] type . { } type ."),
        "int float str list map "
    );
    assert_eq!(err("1.0 0 /"), "division by zero");
}

#[test]
fn lists_and_maps() {
    assert_eq!(out("[ 1 2 3 ] dup len . 1 get ."), "3 2 ");
    assert_eq!(out("[ 1 \"a\" [ 2.5 ] ] ."), "[1,\"a\",[2.5]] ");
    assert_eq!(out("[ ] 1 push 2 push -1 get ."), "2 ");
    assert_eq!(out("[ 1 2 3 ] pop . ."), "3 [1,2] ");
    assert_eq!(
        out("{ \"b\" 2 \"a\" 1 } dup keys . values ."),
        "[\"a\",\"b\"] [1,2] "
    );
    assert_eq!(out("{ } \"k\" \"v\" put \"k\" get ."), "v ");
    assert_eq!(out("{ \"k\" 1 } \"k\" del len ."), "0 ");
    assert_eq!(out("{ \"k\" 1 } dup \"k\" has? . \"z\" has? ."), "1 0 ");
    assert_eq!(out("{ \"k\" 1 } \"z\" 7 get-or ."), "7 ");
    assert_eq!(
        out("[ 3 1 2 ] sort . [ 1 2 ] [ 3 ] cat . [ 1 2 3 ] reverse ."),
        "[1,2,3] [1,2,3] [3,2,1] "
    );
    assert_eq!(out("[ 1 2 3 ] 0 9 put ."), "[9,2,3] ");
    assert_eq!(out("5 range sum . [ 1 2 3 4 ] 1 3 slice ."), "10 [2,3] ");
    assert_eq!(
        out("[ 1 2 ] 2 contains? . [ 1 2 ] first . [ 1 2 ] last ."),
        "1 1 2 "
    );
    // 值是不可变的：改动产生新值，旧的不变
    assert_eq!(out("[ 1 ] dup 2 push len . len ."), "2 1 ");
    assert!(err("[ 1 ] 5 get").contains("index out of range"));
    assert!(err("{ } \"x\" get").contains("no such key"));
    assert!(err("[ 1 2 }").contains("mismatched"));
    assert!(err("{ 1 }").contains("pairs"));
}

#[test]
fn iteration() {
    assert_eq!(out("[ 1 2 3 ] for dup * . next"), "1 4 9 ");
    assert_eq!(out("{ \"a\" 1 \"b\" 2 } for swap emit . next"), "a1 b2 ");
    assert_eq!(out("\"hé!\" for emit \",\" emit next"), "h,é,!,");
    assert_eq!(out("[ ] for . next \"done\" emit"), "done");
    assert_eq!(out("[ \"x\" \"y\" ] for i . drop next"), "0 1 ");
    // 用 for 和 push 做 map / filter
    assert_eq!(
        out("[ ] [ 1 2 3 4 ] for dup 2 mod 0 = if push else drop then next ."),
        "[2,4] "
    );
    assert_eq!(out("0 begin dup 3 < while dup . 1 + repeat drop"), "0 1 2 ");
    // exit 跳出循环时循环栈收回
    assert_eq!(
        out(": f [ 1 2 3 ] for dup 2 = if exit then drop next 0 ; f . 5 0 do i loop depth ."),
        "2 5 "
    );
}

#[test]
fn strings() {
    assert_eq!(
        out("\"a,b,,c\" \",\" split dup len . \"-\" join ."),
        "4 a-b--c "
    );
    assert_eq!(
        out("\"hello world\" \"world\" find . \"hello\" \"z\" find ."),
        "6 -1 "
    );
    assert_eq!(out("\"aXbXc\" \"X\" \"--\" replace ."), "a--b--c ");
    assert_eq!(
        out("\"héllo\" 1 3 slice . \"héllo\" -2 99 slice ."),
        "él lo "
    );
    assert_eq!(
        out("\"MiXeD\" dup upper . lower . \"  x \" trim emit"),
        "MIXED mixed x"
    );
    assert_eq!(
        out("\"prefix-x\" dup \"prefix\" starts? . \"-x\" ends? ."),
        "1 1 "
    );
    assert_eq!(out("\"needle in hay\" \"in\" contains? ."), "1 ");
    assert_eq!(
        out("\"bob@ex.com\" \"^\\\\w+@\\\\w+\\\\.com$\" match? ."),
        "1 "
    );
    assert_eq!(
        out("\"id=42;\" \"id=(\\\\d+)\" match ."),
        "[\"id=42\",\"42\"] "
    );
    assert_eq!(out("\"abc\" \"z\" match len ."), "0 ");
    assert_eq!(out("\"abc\" 1 get . \"a b\" words len ."), "b 2 ");
    assert!(err("\"x\" \"(\" match?").contains("regex"));
}

#[test]
fn json_words() {
    assert_eq!(
            out("\"{\\\"a\\\":[1,2.5,\\\"x\\\"],\\\"b\\\":{\\\"c\\\":true}}\" json> dup \"a\" get 1 get . \"b\" get \"c\" get ."),
            "2.5 true "
        );
    assert_eq!(
        out("{ \"n\" 1 \"s\" \"q\\\"\" \"l\" [ 1.0 ] } >json emit"),
        "{\"l\":[1.0],\"n\":1,\"s\":\"q\\\"\"}"
    );
    assert!(err("\"{\" json>").contains("json"));
}

#[test]
fn exceptions() {
    assert_eq!(
        out("try 1 0 / catch \"error\" get . end"),
        "division by zero "
    );
    assert_eq!(
        out("try \"boom\" throw catch dup \"kind\" get . error-msg . end"),
        "throw boom "
    );
    assert_eq!(
        out("try 5 . catch drop \"no\" . end \"after\" ."),
        "5 after "
    );
    // 栈回到 try 时的深度，错误值在栈顶
    assert_eq!(out("1 2 try 3 4 \"x\" throw catch drop end depth ."), "2 ");
    // 词里抛出、外层接住，调用帧和命名值都收回
    assert_eq!(
        out(": inner 7 -> a \"bad\" throw ; : outer try inner catch error-msg end ; outer ."),
        "bad "
    );
    // 嵌套
    assert_eq!(
        out("try try \"in\" throw catch error-msg \"!\" cat throw end catch error-msg . end"),
        "in! "
    );
    assert_eq!(
        out("\"m\" error error? . 5 error? . \"m\" error ok? ."),
        "1 0 0 "
    );
    assert_eq!(err("\"boom\" throw"), "uncaught error: boom");
    assert_eq!(err("{ \"why\" 1 } throw"), "uncaught error: {\"why\":1}");
    // 燃料耗尽接不住
    let lim = Limits {
        fuel: 500,
        ..Limits::default()
    };
    let e = eval(
        "try begin 0 until catch drop end",
        &[],
        vec![],
        &lim,
        &mut NoHost,
    );
    assert_eq!(e.result, Err("out of fuel".into()));
    assert!(compile("try 1", &[]).is_err());
    assert!(compile("catch", &[]).is_err());
    assert!(compile("try 1 end", &[]).is_err());
}

#[test]
fn tool_errors_are_catchable() {
    struct Failing;
    impl Host for Failing {
        fn call(&mut self, t: Tool, _a: Vec<Value>) -> Result<Option<Value>, String> {
            Err(format!("{} is down", t.name()))
        }
    }
    let e = eval(
        "try \"q\" ask catch dup \"tool\" get . error-msg . end",
        &["ask"],
        vec![],
        &Limits::default(),
        &mut Failing,
    );
    assert_eq!(e.out, "ask ask is down ");
    let e = eval(
        "\"q\" ask",
        &["ask"],
        vec![],
        &Limits::default(),
        &mut Failing,
    );
    assert_eq!(e.result, Err("ask: ask is down".into()));
    // 取消接不住
    struct Cancel;
    impl Host for Cancel {
        fn call(&mut self, _: Tool, _: Vec<Value>) -> Result<Option<Value>, String> {
            Err("cancelled".into())
        }
        fn cancelled(&self) -> Option<String> {
            Some("cancelled by the control plane".into())
        }
    }
    let e = eval(
        "try \"q\" ask catch drop end",
        &["ask"],
        vec![],
        &Limits::default(),
        &mut Cancel,
    );
    assert_eq!(e.result, Err("cancelled by the control plane".into()));
}

#[test]
fn named_values() {
    assert_eq!(out("10 -> n n n * ."), "100 ");
    assert_eq!(out("1 -> x 2 -> x x ."), "2 ");
    assert_eq!(out(": sq -> v v v * ; 7 sq . 3 sq ."), "49 9 ");
    // 命名值在每次调用里是自己的（递归）
    assert_eq!(
        out(": fib -> n n 2 < if n else n 1 - recurse n 2 - recurse + then ; 15 fib ."),
        "610 "
    );
    // 词能读顶层的命名值；顶层命名值可以遮住标准库的词
    assert_eq!(
        out("5 -> base : add base + ; 1 add . 3 -> first first ."),
        "6 3 "
    );
    assert!(compile("1 -> dup", &[]).is_err());
    assert!(compile(": w ; 1 -> w", &[]).is_err());
    assert!(compile("1 -> if", &[]).is_err());
}

#[test]
fn prelude_words() {
    assert_eq!(
        out("1 2 nip . 1 2 tuck . . . 3 neg . -4 abs ."),
        "2 2 1 2 -3 4 "
    );
    assert_eq!(
        out("3 7 min . 3 7 max . 2 3 <> . 3 3 <= . 4 3 >= ."),
        "3 7 1 1 1 "
    );
    assert_eq!(
        out("\"\" empty? . [ 1 2 3 ] sum . 1 2 2dup + . . ."),
        "1 6 3 2 1 "
    );
    assert_eq!(out("1 \"fine\" assert \"ok\" ."), "ok ");
    assert_eq!(err("0 \"must hold\" assert"), "uncaught error: must hold");
    assert_eq!(out("1 2 3 2 pick . depth . .s"), "1 3 <3> 1 2 3 \n");
    let v = vocabulary();
    for w in ["dup", "for", "sum", "kv!", "json>", "try"] {
        assert!(v.contains(&w), "{w}");
    }
}

#[test]
fn limits_on_new_values() {
    let lim = Limits {
        max_items: 10,
        ..Limits::default()
    };
    let e = eval("[ ] 20 0 do i push loop", &[], vec![], &lim, &mut NoHost);
    assert_eq!(e.result, Err("list too long".into()));
    let lim = Limits {
        max_str: 8,
        ..Limits::default()
    };
    let e = eval("\"abcdef\" dup cat", &[], vec![], &lim, &mut NoHost);
    assert_eq!(e.result, Err("string too long".into()));
    // 列表里的字符串也算内存
    let lim = Limits {
        max_mem: 4096,
        ..Limits::default()
    };
    let e = eval(
        "[ ] 100 0 do \"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\" push loop",
        &[],
        vec![],
        &lim,
        &mut NoHost,
    );
    assert_eq!(e.result, Err(OOM.into()));
    // 默认字符串上限是 64 KiB
    assert_eq!(Limits::default().max_str, 64 * 1024);
    let e = eval(
        "\"x\" 12 0 do dup cat loop len .",
        &[],
        vec![],
        &Limits::default(),
        &mut NoHost,
    );
    assert_eq!(e.out, "4096 ");
}

#[test]
fn hook_context_and_verdicts() {
    struct Ctx;
    impl Host for Ctx {
        fn call(&mut self, _: Tool, _: Vec<Value>) -> Result<Option<Value>, String> {
            Ok(None)
        }
        fn context(&self) -> Option<Value> {
            Some(Value::map_of(&[
                ("tool", Value::str("http")),
                (
                    "args",
                    Value::list(vec![
                        Value::str("POST"),
                        Value::str("http://x"),
                        Value::str("{}"),
                    ]),
                ),
            ]))
        }
    }
    let e = eval(
        "event \"args\" get 0 get \"POST\" = if \"approval: writes need a human\" else 1 then",
        &[],
        vec![],
        &Limits::default(),
        &mut Ctx,
    );
    assert_eq!(e.verdict(), Verdict::Approval("writes need a human".into()));
    assert!(e.allows());
    let e = eval("0", &[], vec![], &Limits::default(), &mut Ctx);
    assert_eq!(e.verdict(), Verdict::Deny);
    let e = eval("event len .", &[], vec![], &Limits::default(), &mut NoHost);
    assert_eq!(e.out, "0 ");
}

/// 记下检查点、按脚本回答工具调用的宿主
struct Recorder {
    answers: Vec<&'static str>,
    calls: usize,
    snaps: Vec<String>,
    fail_at: Option<usize>,
}
impl Host for Recorder {
    fn call(&mut self, _t: Tool, _a: Vec<Value>) -> Result<Option<Value>, String> {
        self.calls += 1;
        if self.fail_at == Some(self.calls) {
            return Err("node lost".into());
        }
        Ok(Some(Value::str(
            self.answers[(self.calls - 1) % self.answers.len()],
        )))
    }
    fn wants_checkpoint(&self) -> bool {
        true
    }
    fn checkpoint(&mut self, s: String) {
        self.snaps.push(s);
    }
}

#[test]
fn checkpoint_and_resume() {
    let src = r#"
            0 -> total
            : step -> k  k ask num total + -> total ;
            [ "a" "b" "c" ] for
              "item " emit dup emit cr
              try step catch drop "skip" emit cr end
            next
            { "total" total } >json emit
        "#;
    let p = compile(src, &["ask"]).unwrap();
    // 一口气跑完
    let mut h = Recorder {
        answers: vec!["1", "2", "3"],
        calls: 0,
        snaps: vec![],
        fail_at: None,
    };
    let full = run(&p, vec![], &Limits::default(), &mut h);
    assert!(full.result.is_ok(), "{:?}", full.result);
    assert_eq!(h.snaps.len(), 3);
    // 第二次工具调用之后的检查点上接着跑（换了一个宿主，就像换了节点）
    let mut h2 = Recorder {
        answers: vec!["3"],
        calls: 0,
        snaps: vec![],
        fail_at: None,
    };
    let resumed = resume(&p, &h.snaps[1], &Limits::default(), &mut h2).unwrap();
    assert_eq!(h2.calls, 1, "only the third call runs again");
    assert_eq!(resumed.out, full.out);
    assert_eq!(resumed.fuel_used, full.fuel_used);
    assert!(full.out.ends_with("{\"total\":6}"), "{}", full.out);
    // 别的程序的检查点不认
    let other = compile("1 .", &[]).unwrap();
    assert!(resume(&other, &h.snaps[0], &Limits::default(), &mut NoHost).is_err());
    assert!(resume(&p, "{\"v\":1}", &Limits::default(), &mut NoHost).is_err());
    assert!(resume(&p, "garbage", &Limits::default(), &mut NoHost).is_err());
    // 内容被改坏（地址越界）也不认
    let bad = h.snaps[0].replace("\"pc\":", "\"pc\":9999");
    assert!(resume(&p, &bad, &Limits::default(), &mut NoHost).is_err());
}

#[test]
fn checkpoint_inside_nested_state() {
    // 检查点落在 try 块、do 循环和映射遍历里面
    let src = r#": w -> m m for drop 2 0 do try "q" ask emit catch drop end loop next ; { "x" 1 "y" 2 } w"#;
    let p = compile(src, &["ask"]).unwrap();
    let mut h = Recorder {
        answers: vec!["A", "B", "C", "D"],
        calls: 0,
        snaps: vec![],
        fail_at: None,
    };
    let full = run(&p, vec![], &Limits::default(), &mut h);
    assert_eq!(full.out, "ABCD");
    for (i, s) in h.snaps.iter().enumerate() {
        let mut h2 = Recorder {
            answers: vec!["B", "C", "D"],
            calls: 0,
            snaps: vec![],
            fail_at: None,
        };
        h2.answers.drain(..i);
        if h2.answers.is_empty() {
            h2.answers.push("-");
        }
        let r = resume(&p, s, &Limits::default(), &mut h2).unwrap();
        assert!(r.result.is_ok());
        assert_eq!(r.out, "ABCD", "resumed from checkpoint {i}");
    }
}

#[test]
fn examples_compile() {
    let all = ["kv", "ask", "notify", "call", "api", "http", "tcp", "udp"];
    for (name, src) in [
        ("hello", include_str!("../../../examples/hello.ak")),
        ("fact", include_str!("../../../examples/fact.ak")),
        ("memory", include_str!("../../../examples/memory.ak")),
        ("ask", include_str!("../../../examples/ask.ak")),
        ("notify", include_str!("../../../examples/notify.ak")),
        (
            "audit-exit",
            include_str!("../../../examples/hooks/audit-exit.ak"),
        ),
        (
            "count-tools",
            include_str!("../../../examples/hooks/count-tools.ak"),
        ),
        (
            "limit-ask",
            include_str!("../../../examples/hooks/limit-ask.ak"),
        ),
        ("no-ask", include_str!("../../../examples/hooks/no-ask.ak")),
        (
            "approve-writes",
            include_str!("../../../examples/hooks/approve-writes.ak"),
        ),
    ] {
        assert!(
            compile(src, &all).is_ok(),
            "{name}: {:?}",
            compile(src, &all).err()
        );
    }
    // 清单里的程序（缩进 4 格的 program: | 块）
    let y = include_str!("../../../examples/manifests/agent-runtime.yaml");
    let prog: Vec<&str> = y
        .split("program: |\n")
        .nth(1)
        .unwrap()
        .lines()
        .map(|l| l.get(4..).unwrap_or(""))
        .collect();
    let prog = prog.join("\n");
    compile(&prog, &all).unwrap();
}

#[test]
fn approve_writes_example() {
    struct Ev(Value);
    impl Host for Ev {
        fn call(&mut self, _: Tool, _: Vec<Value>) -> Result<Option<Value>, String> {
            Ok(None)
        }
        fn context(&self) -> Option<Value> {
            Some(self.0.clone())
        }
    }
    let src = include_str!("../../../examples/hooks/approve-writes.ak");
    let ev = |tool: &str, method: &str| {
        Ev(Value::map_of(&[
            ("tool", Value::str(tool)),
            (
                "args",
                Value::list(vec![
                    Value::str(method),
                    Value::str("http://x/y"),
                    Value::str(""),
                ]),
            ),
        ]))
    };
    let e = eval(
        src,
        &[],
        vec![],
        &Limits::default(),
        &mut ev("http", "POST"),
    );
    assert_eq!(e.verdict(), Verdict::Approval("http://x/y".into()));
    let e = eval(src, &[], vec![], &Limits::default(), &mut ev("http", "get"));
    assert_eq!(e.verdict(), Verdict::Allow);
    let e = eval(src, &[], vec![], &Limits::default(), &mut ev("kv!", "k"));
    assert_eq!(e.verdict(), Verdict::Allow);
}

#[test]
fn quotations_and_higher_order() {
    assert_eq!(out("[ 1 2 3 ] [: dup * ;] map ."), "[1,4,9] ");
    assert_eq!(out("[ 1 2 3 4 5 ] [: 2 mod 1 = ;] filter ."), "[1,3,5] ");
    assert_eq!(out("[ 1 2 3 4 ] 0 [: + ;] reduce ."), "10 ");
    assert_eq!(out("[ 3 1 2 ] [: . ;] each"), "3 1 2 ");
    assert_eq!(
        out("[ \"bbb\" \"a\" \"cc\" ] [: len ;] sort-by ."),
        "[\"a\",\"cc\",\"bbb\"] "
    );
    assert_eq!(out("3 [: \"x\" emit ;] times"), "xxx");
    assert_eq!(
        out("[ 1 5 ] [: 4 > ;] any? . [ 1 5 ] [: 4 > ;] all? ."),
        "1 0 "
    );
    // 映射：按值处理，键不变
    assert_eq!(
        out("{ \"a\" 1 \"b\" 2 } [: 10 * ;] map ."),
        "{\"a\":10,\"b\":20} "
    );
    assert_eq!(out("{ \"a\" 1 \"b\" 2 } [: 1 > ;] filter ."), "{\"b\":2} ");
    assert_eq!(out("{ \"a\" 1 \"b\" 2 } 0 [: + ;] reduce ."), "3 ");
    assert_eq!(out("{ \"a\" 1 } [: swap emit emit ;] each"), "a1");
    // ' 取词：自己定义的、标准库的、内置的
    assert_eq!(out(": sq dup * ; [ 2 3 ] ' sq map ."), "[4,9] ");
    assert_eq!(out("[ -2 3 ] ' abs map . 5 ' 1+ execute ."), "[2,3] 6 ");
    assert_eq!(out("[ \"a\" \"b\" ] ' upper map ."), "[\"A\",\"B\"] ");
    assert_eq!(out("2 3 ' + execute ."), "5 ");
    // 闭包：按值捕获外层词的命名值
    assert_eq!(
        out(": scale -> k [: k * ;] map ; [ 1 2 ] 10 scale ."),
        "[10,20] "
    );
    assert_eq!(
        out(": adder -> n [: n + ;] ; 5 adder -> add5 1 add5 execute ."),
        "6 "
    );
    assert_eq!(
        out(": nest -> a [: -> b [: a b + + ;] ;] ; 1 nest 2 swap execute 3 swap execute ."),
        "6 "
    );
    // 捕获的是一份值：匿名词里改它不影响外面
    assert_eq!(out(": f 1 -> x [: 99 -> x x ;] execute . x . ; f"), "99 1 ");
    // 顶层的命名值直接用（不捕获）
    assert_eq!(out("100 -> base [ 1 ] [: base + ;] map ."), "[101] ");
    // 匿名词里的 recurse 和 exit
    assert_eq!(
        out("5 [: dup 1 > if dup 1 - recurse * then ;] execute ."),
        "120 "
    );
    assert_eq!(
        out(": g -> k 4 [: dup 0 = if exit then dup k * . 1 - recurse ;] execute drop ; 3 g"),
        "12 9 6 3 "
    );
    assert_eq!(out("[: ;] type ."), "xt ");
    // 编译错误
    assert!(err("[: 1").contains("unterminated '[:'"));
    assert!(err("1 ;]").contains("without '[:'"));
    assert!(err("[: 1 ; ;]").contains("';]'"));
    assert!(err("' nosuch").contains("needs the name of a word"));
    assert!(err("1 execute").contains("execution token"));
    // 权限：' 取工具也查
    assert!(compile("' ask", &[]).is_err());
    assert!(compile("' ask", &["ask"]).is_ok());
}

#[test]
fn booleans_and_null() {
    assert_eq!(out("true . false . null ."), "true false null ");
    assert_eq!(out("true type . null type ."), "bool null ");
    assert_eq!(
        out("\"[true,false,null]\" json> dup >json emit cr for type . next"),
        "[true,false,null]\nbool bool null "
    );
    // 老程序：和 1 / 0、空串比较照常相等
    assert_eq!(out("\"{\\\"ok\\\":true}\" json> \"ok\" get 1 = ."), "1 ");
    assert_eq!(out("\"{\\\"x\\\":null}\" json> \"x\" get \"\" = ."), "1 ");
    assert_eq!(
        out("true if 1 . then false if 2 . then null if 3 . then"),
        "1 "
    );
    assert_eq!(
        out("{ \"a\" true \"b\" null } >json emit"),
        "{\"a\":true,\"b\":null}"
    );
    assert_eq!(out("true bool? . 1 bool? . null null? ."), "1 0 1 ");
}

#[test]
fn math_functions() {
    assert_eq!(
        out("0 sin . 0 cos . 1 exp 2.718281828459045 = ."),
        "0.0 1.0 1 "
    );
    assert_eq!(out("100 log10 . 8 log2 . 1 ln ."), "2.0 3.0 0.0 ");
    assert_eq!(out("pi 2 / sin ."), "1.0 ");
    assert_eq!(out("1 1 atan2 4 * pi = ."), "1 ");
    assert_eq!(
        out("2 0.5 pow 2 sqrt = . 27 1.0 3 / pow 3 - abs 1e-12 < ."),
        "1 1 "
    );
    assert_eq!(
        out("2 10 pow . 2 -1 pow . 2.5 trunc . -2.5 round ."),
        "1024 0.5 2.0 -3 "
    );
    assert!(err("0 ln").contains("not positive"));
    assert!(err("2 asin").contains("between -1 and 1"));
    assert_eq!(out("-8 0.5 pow ."), "nan ");
}

#[test]
fn shared_values_counted_once() {
    // 一个大约 40 KiB 的列表被引用 8 次：按引用算会超过 64 KiB，精确地算不会
    let src = "4000 range -> big big big big big big big big depth .";
    let lim = Limits {
        max_mem: 96 * 1024,
        ..Limits::default()
    };
    let e = eval(src, &[], vec![], &lim, &mut NoHost);
    assert!(e.result.is_ok(), "{:?}", e.result);
    assert_eq!(e.out, "7 ");
    // 真的有 8 份不同的列表时还是超
    let src = "8 0 do 4000 range i push loop";
    let e = eval(src, &[], vec![], &lim, &mut NoHost);
    assert_eq!(e.result, Err(OOM.into()));
    // dup 以后改一份：复制出来的那份是真的新内存
    let src = "4000 range dup 0 push swap 1 push";
    let lim = Limits {
        max_mem: 100 * 1024,
        ..Limits::default()
    };
    assert_eq!(
        eval(src, &[], vec![], &lim, &mut NoHost).result,
        Err(OOM.into())
    );
    // for 的容器和命名值是同一个列表
    let src = "4000 range -> big big for drop next big for drop next";
    let lim = Limits {
        max_mem: 72 * 1024,
        ..Limits::default()
    };
    assert!(eval(src, &[], vec![], &lim, &mut NoHost).result.is_ok());
}

#[test]
fn checkpoint_with_quotations() {
    // 匿名词（带捕获的值）在检查点里原样保存，恢复以后接着用
    let src = ": mk -> k [: k * ;] ; 3 mk -> f \"x\" ask drop [ 1 2 ] f map . \"y\" ask drop 5 f execute .";
    let p = compile(src, &["ask"]).unwrap();
    let rec = || Recorder {
        answers: vec!["a"],
        calls: 0,
        snaps: vec![],
        fail_at: None,
    };
    let mut h = rec();
    let e = run(&p, vec![], &Limits::default(), &mut h);
    assert!(e.result.is_ok(), "{:?}", e.result);
    assert_eq!(e.out, "[3,6] 15 ");
    let first = h.snaps[0].clone();
    assert!(first.contains("xt"), "{first}");
    let mut h2 = rec();
    let e = resume(&p, &first, &Limits::default(), &mut h2).unwrap();
    assert!(e.result.is_ok(), "{:?}", e.result);
    assert_eq!(e.out, "[3,6] 15 ");
    // 伪造的执行令牌（地址不是词的开头）不认
    let bad = first.replacen("\\u0000xt\":[", "\\u0000xt\":[1,", 1);
    assert!(resume(&p, &bad, &Limits::default(), &mut h2).is_err());
}

#[test]
fn regex_words() {
    assert_eq!(
        out("\"bob@ex.com\" \"(?<user>\\\\w+)@(?<host>[\\\\w.]+)\" match-named >json emit"),
        "{\"0\":\"bob@ex.com\",\"host\":\"ex.com\",\"user\":\"bob\"}"
    );
    assert_eq!(out("\"x\" \"(?<a>y)\" match-named len ."), "0 ");
    assert_eq!(
        out("\"a1 b22 c333\" \"([a-z])(\\\\d+)\" match-all >json emit"),
        "[[\"a1\",\"a\",\"1\"],[\"b22\",\"b\",\"22\"],[\"c333\",\"c\",\"333\"]]"
    );
    assert_eq!(out("\"abc\" \"x*\" match-all len ."), "4 ");
    assert_eq!(
        out("\"2026-12-29\" \"(?<y>\\\\d+)-(\\\\d+)-(\\\\d+)\" \"$3/$2/${y} $$\" replace-re emit"),
        "29/12/2026 $"
    );
    assert_eq!(out("\"aaa\" \"a\" \"b\" replace-re emit"), "bbb");
    assert_eq!(out("\"abc\" \"\" \"-\" replace-re emit"), "-a-b-c-");
    assert_eq!(out("\"hey hey you\" \"(\\\\w+) \\\\1\" match? ."), "1 ");
    assert_eq!(
        out("\"cost $42\" \"(?<=\\\\$)\\\\d+\" match first emit"),
        "42"
    );
    assert_eq!(
        out("\"日本語テキスト\" \"\\\\p{Han}+\" match first emit"),
        "日本語"
    );
}

/// `par`：几个执行令牌各自在新的虚拟机里跑，结果按顺序；不并发的宿主上按顺序跑。
#[test]
fn par_lanes() {
    // 结果按线的顺序，栈顶是结果，空栈是 null；捕获的值带进去
    assert_eq!(
        out("10 -> n [ [: 1 2 + ;] [: n 2 * ;] [: ;] ] par >json emit"),
        "[3,20,null]"
    );
    // ' 词也行；线的输出按顺序接上
    assert_eq!(
        out(": a \"A\" emit 1 ; : b \"B\" emit 2 ; [ ' a ' b ] par >json emit"),
        "AB[1,2]"
    );
    // 全局命名值是拷贝：线里改的不带回来，线里看得到 par 之前的值
    assert_eq!(
        out("5 -> g [ [: g 1 + -> g g ;] [: g ;] ] par >json emit g ."),
        "[6,5]5 "
    );
    // 线里没接住的错误：par 抛出第一条线的错误，外面的 try 能接住；线里自己接住的照常
    assert_eq!(
        out("try [ [: 1 ;] [: \"boom\" throw ;] [: \"second\" throw ;] ] par catch \"error\" get emit end"),
        "boom"
    );
    assert_eq!(
        out("[ [: try \"x\" throw catch drop 7 end ;] ] par >json emit"),
        "[7]"
    );
    // 空列表
    assert_eq!(out("[ ] par len ."), "0 ");
    // 不是执行令牌、太多条线
    assert!(err("[ 1 ] par").contains("execution tokens"));
    assert!(err("[ 17 0 do [: ;] loop ] par").contains("at most 16"));
    // 燃料：几条线加起来扣
    let p = compile(
        "[ [: 0 2000 0 do 1 + loop ;] [: 0 2000 0 do 1 + loop ;] ] par",
        &[],
    )
    .unwrap();
    let lim = Limits {
        fuel: 6000,
        ..Limits::default()
    };
    let e = run(&p, vec![], &lim, &mut NoHost);
    assert_eq!(e.result, Err("out of fuel".into()));
}

/// 并发的宿主：par 交给宿主，宿主每条线一个自己的宿主（这里按倒序跑，结果仍按线的顺序排）
#[test]
fn par_host_runs_lanes() {
    struct H(Vec<String>);
    impl Host for H {
        fn call(&mut self, _t: Tool, a: Vec<Value>) -> Result<Option<Value>, String> {
            self.0.push(a[0].to_string());
            Ok(Some(Value::str(&alloc::format!("got {}", a[0]))))
        }
        fn par(&mut self, p: &Program, lanes: &[Lane], lim: &Limits) -> Option<Vec<LaneOut>> {
            let mut outs: Vec<(usize, LaneOut)> = lanes
                .iter()
                .rev()
                .map(|l| (l.index, run_lane(p, l, lim, self)))
                .collect();
            outs.sort_by_key(|(i, _)| *i);
            Some(outs.into_iter().map(|(_, o)| o).collect())
        }
    }
    let p = compile(
        "[ [: \"a\" ask ;] [: \"b\" ask ;] ] par >json emit",
        &["ask"],
    )
    .unwrap();
    let mut h = H(Vec::new());
    let e = run(&p, vec![], &Limits::default(), &mut h);
    assert_eq!(e.result, Ok(()));
    assert_eq!(e.out, "[\"got a\",\"got b\"]");
    assert_eq!(h.0, vec!["b".to_string(), "a".to_string()]);
}

#[test]
fn memory_use_is_reported_before_tool_calls_and_at_ticks() {
    // 每次工具调用前报一次：一个 64 KiB 的字符串放在命名值里以后，报的数至少这么大
    struct Rec(Vec<u64>);
    impl Host for Rec {
        fn call(&mut self, _: Tool, _: Vec<Value>) -> Result<Option<Value>, String> {
            Ok(Some(Value::Str("n1".into())))
        }
        fn mem_usage(&mut self, u: MemUsage) {
            self.0.push(u.used);
        }
    }
    let mut h = Rec(Vec::new());
    let e = eval(
        "node drop \"x\" 16 0 do dup cat loop -> big node drop",
        &[],
        vec![],
        &Limits {
            max_mem: 1 << 20,
            ..Limits::default()
        },
        &mut h,
    );
    assert!(e.result.is_ok(), "{:?}", e.result);
    assert_eq!(h.0.len(), 2, "{:?}", h.0);
    assert!(h.0[0] < 65536 && h.0[1] >= 65536, "{:?}", h.0);
    // 纯计算的循环：每 4096 条指令一次
    let mut h = Rec(Vec::new());
    let e = eval("20000 0 do loop", &[], vec![], &Limits::default(), &mut h);
    assert!(e.result.is_ok());
    assert!(h.0.len() >= 4, "{:?}", h.0);
}
