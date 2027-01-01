//! 幂等键的大结果：有副作用的调用的结果超过 [`CHUNK`] 时，节点分块报（`DONE … part=i parts=n sum=`），
//! 控制面一块一个对象存在 `journal_parts` 里（键 `任务/编号/块号`，随状态持久化、随高可用复制，不塞进
//! 一个 Pod 的调用日志那一个对象里，所以日志改一次不用把大结果重写一遍）。最后一块到了、按 FNV-1a 校验和
//! 拼得对，这次调用才算做完（`meta` 记着块数、校验和、长度）；块不齐、校验和不对的不算（重放时“结果未知”）。
//!
//! 重放到这个编号（`BEGIN`）时控制面回 `parts\n块数\nok|err\n校验和`，节点一块一块要（`BEGIN … part=i`），
//! 拼好核对以后当成缓存的结果用。结果最多 [`MAX`]（更大的照旧不缓存，重放时“结果未知”）。
use crate::state::State;
use ak_proto::{Line, Msg};

/// 每块多大（节点按它分，编成十六进制的一行 256 KiB）
pub const CHUNK: usize = 128 * 1024;
/// 缓存的结果最多多大
pub const MAX: usize = 16 << 20;

fn key(task: u64, seq: u64, part: &str) -> String {
    format!("{task}/{seq}/{part}")
}

/// 一次调用的大结果的说明：(块数, 校验和, 成功)
pub fn meta(s: &State, task: u64, seq: u64) -> Option<(u32, u64, bool)> {
    let m = s.journal_parts.get(&key(task, seq, "meta"))?;
    let mut w = m.split_whitespace();
    Some((
        w.next()?.parse().ok()?,
        w.next()?.parse().ok()?,
        w.next()? == "ok",
    ))
}

/// 节点报来的一块（`DONE task= seq= status= part= parts= sum= text=`）；最后一块齐了返回 true
/// （调用方把这次调用记成做完）
pub fn on_part(s: &mut State, task: u64, seq: u64, m: &Msg) -> bool {
    let (Some(i), Some(n), Some(sum)) = (m.get_u64("part"), m.get_u64("parts"), m.get_u64("sum"))
    else {
        return false;
    };
    if n == 0 || i >= n || n as usize > MAX.div_ceil(CHUNK) {
        return false;
    }
    let text = m.get_text("text").unwrap_or_default();
    s.journal_parts.insert(key(task, seq, &i.to_string()), text);
    if i + 1 < n {
        return false;
    }
    // 最后一块：拼起来核对
    let mut all = String::new();
    for j in 0..n {
        match s.journal_parts.get(&key(task, seq, &j.to_string())) {
            Some(p) => all.push_str(p),
            None => {
                forget(s, task, |q| q == seq);
                return false;
            }
        }
    }
    if ak_proto::delta::fnv64(&all) != sum {
        forget(s, task, |q| q == seq);
        return false;
    }
    let ok = m.get("status") == Some("ok");
    s.journal_parts.insert(
        key(task, seq, "meta"),
        format!("{n} {sum} {}", if ok { "ok" } else { "err" }),
    );
    true
}

/// 重放时的回答：`parts\n块数\nok|err\n校验和`
pub fn replay_head(n: u32, sum: u64, ok: bool) -> String {
    format!("parts\n{n}\n{}\n{sum}", if ok { "ok" } else { "err" })
}

/// `BEGIN … part=i`：回第 i 块
pub fn on_fetch(s: &State, task: u64, seq: u64, part: u64, l: Line) -> String {
    match s.journal_parts.get(&key(task, seq, &part.to_string())) {
        Some(p) if meta(s, task, seq).is_some() => l.text("text", p).finish(),
        _ => l
            .text(
                "error",
                &format!("outcome unknown: the cached result of call #{seq} is incomplete"),
            )
            .finish(),
    }
}

/// 不要了的调用的块（检查点覆盖了、Pod 结束了）：`drop` 说哪些编号
pub fn forget(s: &mut State, task: u64, drop: impl Fn(u64) -> bool) {
    let prefix = format!("{task}/");
    let gone: Vec<String> = s
        .journal_parts
        .range(prefix.clone()..)
        .take_while(|(k, _)| k.starts_with(&prefix))
        .filter(|(k, _)| {
            k[prefix.len()..]
                .split('/')
                .next()
                .and_then(|x| x.parse().ok())
                .is_some_and(&drop)
        })
        .map(|(k, _)| k.clone())
        .collect();
    for k in gone {
        s.journal_parts.remove(&k);
    }
}

pub fn part_json(k: &String, v: &String) -> String {
    crate::json::Obj::new().s("key", k).s("text", v).finish()
}

pub fn restore_part(s: &mut State, j: &crate::json::Json) -> Result<(), String> {
    let k = j
        .get("key")
        .and_then(crate::json::Json::str)
        .ok_or("journal_parts.key")?;
    let v = j.get("text").and_then(crate::json::Json::str).unwrap_or("");
    s.journal_parts.insert(k.to_string(), v.to_string());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Meta, Phase, TaskSpec};

    #[test]
    fn big_results_are_stored_in_chunks_and_dropped_with_the_call() {
        let mut s = State::default();
        let mut spec = TaskSpec {
            src: "1".into(),
            fuel: 10,
            ..Default::default()
        };
        spec.agent.checkpoint = true;
        let id = s
            .create_pod(
                Meta {
                    name: "p".into(),
                    namespace: "default".into(),
                    ..Meta::default()
                },
                spec,
            )
            .unwrap();
        {
            let t = s.tasks.get_mut(&id).unwrap();
            t.phase = Phase::Running;
            t.node = Some("n1".into());
            t.attempts = 1;
        }
        let send = |s: &mut State, l: Line| {
            let l = l.finish();
            let m = Msg::parse(&l).unwrap();
            match m.verb {
                "BEGIN" => crate::checkpoint::on_begin(s, "n1", &m),
                "DONE" => crate::checkpoint::on_done(s, "n1", &m),
                _ => crate::checkpoint::on_ckpt(s, "n1", &m),
            }
        };
        let text = "r".repeat(300_000);
        let sum = ak_proto::delta::fnv64(&text);
        let parts: Vec<&str> = vec![&text[..CHUNK], &text[CHUNK..2 * CHUNK], &text[2 * CHUNK..]];
        let done = |i: usize, seq: u64, sum: u64, p: &str| {
            Line::new("DONE")
                .num("task", id)
                .num("seq", seq)
                .kv("status", "ok")
                .num("part", i as u64)
                .num("parts", 3)
                .num("sum", sum)
                .text("text", p)
        };
        for seq in [1, 2] {
            send(
                &mut s,
                Line::new("BEGIN")
                    .num("task", id)
                    .num("seq", seq)
                    .kv("tool", "http"),
            );
        }
        for (i, p) in parts.iter().enumerate() {
            send(&mut s, done(i, 1, sum, p));
        }
        // 第 2 次调用的块校验和不对：不算做完，块也不留
        for (i, p) in parts.iter().enumerate() {
            send(&mut s, done(i, 2, sum + 1, p));
        }
        let call = |s: &State, seq| s.journal[&id].calls[&seq].done.clone();
        assert_eq!(call(&s, 1), Some((true, String::new())));
        assert_eq!(call(&s, 2), None);
        assert_eq!(meta(&s, id, 1), Some((3, sum, true)));
        assert!(meta(&s, id, 2).is_none());
        assert_eq!(
            s.journal_parts.len(),
            4,
            "three parts and the meta of call 1"
        );
        // 重放时一块一块回
        let l = on_fetch(&s, id, 1, 2, Line::new("ANSWER").num("task", id));
        assert_eq!(
            Msg::parse(&l).unwrap().get_text("text").as_deref(),
            Some(parts[2])
        );
        assert!(on_fetch(&s, id, 2, 0, Line::new("ANSWER")).contains("error="));
        // 随状态持久化
        let snap = crate::persist::snapshot(&s);
        let mut t = State::default();
        crate::persist::restore(&mut t, &snap).unwrap();
        assert_eq!(*t.journal_parts, *s.journal_parts);
        // 检查点覆盖了 #1：块一起删掉
        send(
            &mut s,
            Line::new("CKPT")
                .num("task", id)
                .num("run", 1)
                .num("seq", 1)
                .text("counts", "*=1")
                .text("state", "{}"),
        );
        assert!(s.journal_parts.is_empty());
    }
}
