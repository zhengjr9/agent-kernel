//! 模型一轮里要的几个工具调用怎么并发：彼此独立的一起发给节点（节点并发执行），会互相影响的按模型给的
//! 顺序一批一批来。
//!
//! 每个调用按工具和参数算出它碰的“资源”和是不是写：`kv@` / `kv!` 是那个键，`kvs` 是一个前缀，
//! `file@` / `file!` 是那个路径，`http` / `api` 是 URL / 路径（GET、HEAD 是读），`tcp` / `udp` 是目标地址，
//! `call` 是 Service，`notify` 和消息总线的词各是一类，`sleep`、`clock`、`env@` 这些不碰资源；
//! Pod 导出的词、终端和不认识的工具什么都可能碰（`*`）。两个调用碰同一个资源、而且至少一个是写，
//! 就是互相影响：后一个等前一批做完再发。同一批里的调用之间没有先后。
use ak_vm::Tool;

/// 一个调用碰的资源：(键, 是不是写)。键是空串表示不碰任何资源；`*` 是全部；以 `*` 结尾的是前缀
pub type Res = (String, bool);

pub fn resource(word: &str, args: &[String]) -> Res {
    let arg = |i: usize| args.get(i).cloned().unwrap_or_default();
    if word.starts_with("word:") {
        return ("*".into(), true);
    }
    let Some(t) = Tool::from_word(word) else {
        return ("*".into(), true);
    };
    let effect = crate::hstore::tool_effect(word, args);
    match t {
        Tool::KvGet | Tool::HistGet => (format!("kv:{}", arg(0)), false),
        Tool::KvSet | Tool::KvDel | Tool::HistAdd => (format!("kv:{}", arg(0)), true),
        Tool::KvList => (format!("kv:{}*", arg(0)), false),
        Tool::FileGet | Tool::FileGet64 => (format!("file:{}", arg(0)), false),
        Tool::FilePut | Tool::FilePut64 | Tool::FileDel => (format!("file:{}", arg(0)), true),
        Tool::Files => (format!("file:{}*", arg(0)), false),
        Tool::Http | Tool::Api => (format!("url:{}", arg(1)), effect),
        Tool::Tcp | Tool::Udp => (format!("net:{}", arg(0)), true),
        Tool::Call => (format!("svc:{}", arg(0)), true),
        Tool::Notify => ("notify".into(), true),
        Tool::Ping => (String::new(), false),
        Tool::Publish
        | Tool::Subscribe
        | Tool::Receive
        | Tool::Request
        | Tool::Reply
        | Tool::Handoff
        | Tool::Delegate
        | Tool::Agents => (format!("bus:{}", arg(0)), effect),
        Tool::Node
        | Tool::Clock
        | Tool::Time
        | Tool::Ms
        | Tool::Sleep
        | Tool::Env
        | Tool::TtyGet => (String::new(), false),
        _ => ("*".into(), true),
    }
}

fn overlap(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == "*" || b == "*" || a == b {
        return true;
    }
    let pre = |p: &str, x: &str| p.strip_suffix('*').is_some_and(|p| x.starts_with(p));
    pre(a, b) || pre(b, a)
}

/// 两个调用互相影响：碰同一个资源，至少一个是写
pub fn conflict(a: &Res, b: &Res) -> bool {
    (a.1 || b.1) && overlap(&a.0, &b.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(w: &str, a: &[&str]) -> Res {
        resource(w, &a.iter().map(|x| x.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn independent_and_dependent_calls() {
        // 同一个键：写和读互相影响；不同的键、两个读不影响
        assert!(conflict(&r("kv!", &["a", "1"]), &r("kv@", &["a"])));
        assert!(!conflict(&r("kv!", &["a", "1"]), &r("kv@", &["b"])));
        assert!(!conflict(&r("kv@", &["a"]), &r("kv@", &["a"])));
        // 列一个前缀和那个前缀下的写
        assert!(conflict(&r("kvs", &["app/"]), &r("kv!", &["app/x", "1"])));
        assert!(!conflict(&r("kvs", &["app/"]), &r("kv!", &["db/x", "1"])));
        // http：同一个 URL 的两个 POST 按顺序，不同 URL 的、GET 的一起
        let post = |u: &str| r("http", &["POST", u, ""]);
        assert!(conflict(&post("http://a/x"), &post("http://a/x")));
        assert!(!conflict(&post("http://a/x"), &post("http://a/y")));
        assert!(!conflict(
            &r("http", &["GET", "http://a/x", ""]),
            &r("http", &["GET", "http://a/x", ""])
        ));
        // Pod 导出的词、终端什么都可能碰
        assert!(conflict(&r("word:dbl", &["1"]), &r("kv@", &["a"])));
        assert!(conflict(&r("stdin@", &[]), &r("kv@", &["a"])));
        // sleep、clock 不碰资源
        assert!(!conflict(&r("sleep", &["100"]), &r("sleep", &["100"])));
        assert!(!conflict(&r("sleep", &["100"]), &r("word:x", &[])));
        // 通知按顺序
        assert!(conflict(&r("notify", &["a"]), &r("notify", &["b"])));
    }
}
