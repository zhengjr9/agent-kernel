//! 检查点：虚拟机的完整状态和 JSON 文本之间的转换。
//!
//! 格式（版本 1）：
//! `{"v":1,"h":程序指纹,"pc":…,"fuel":…,"calls":…,"out":输出,"stack":[…],"locals":[…],
//!   "globals":[…],"frames":[[ret,base,loops,tries]…],"loops":[[0,i,lim] 或 [1,容器,下标]…],
//!   "tries":[[handler,sp,frames,loops,marks,locals]…],"marks":[[位置,0或1]…]}`
//! 值用 [`crate::json`] 编码（整数、浮点、字符串、列表、映射来回转换类型不变）。
use crate::machine::{Frame, LoopF, TryF, M};
use crate::value::Value;
use crate::{json, Limits, Op, Program, OOM};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

fn int(n: usize) -> Value {
    Value::Int(n as i64)
}

pub(crate) fn save(p: &Program, m: &M) -> String {
    let list = |v: &[Value]| Value::list(v.to_vec());
    let frames = m
        .frames
        .iter()
        .map(|f| {
            Value::list(alloc::vec![
                int(f.ret),
                int(f.base),
                int(f.loops),
                int(f.tries)
            ])
        })
        .collect();
    let loops = m
        .loops
        .iter()
        .map(|l| match l {
            LoopF::Count { i, lim } => {
                Value::list(alloc::vec![Value::Int(0), Value::Int(*i), Value::Int(*lim)])
            }
            LoopF::Each { coll, idx, .. } => {
                Value::list(alloc::vec![Value::Int(1), coll.clone(), int(*idx)])
            }
        })
        .collect();
    let tries = m
        .tries
        .iter()
        .map(|t| {
            Value::list(alloc::vec![
                int(t.handler),
                int(t.sp),
                int(t.frames),
                int(t.loops),
                int(t.marks),
                int(t.locals)
            ])
        })
        .collect();
    let marks = m
        .marks
        .iter()
        .map(|(at, map)| Value::list(alloc::vec![int(*at), Value::Int(*map as i64)]))
        .collect();
    let mut o = BTreeMap::new();
    o.insert("v".to_string(), Value::Int(1));
    o.insert("h".to_string(), Value::Str(format!("{:016x}", p.hash)));
    o.insert("pc".to_string(), int(m.pc));
    o.insert("fuel".to_string(), Value::Int(m.fuel_used as i64));
    o.insert("calls".to_string(), Value::Int(m.calls as i64));
    o.insert("out".to_string(), Value::Str(m.out.clone()));
    o.insert("stack".to_string(), list(&m.stack));
    o.insert("locals".to_string(), list(&m.locals));
    o.insert("globals".to_string(), list(&m.globals));
    o.insert("frames".to_string(), Value::list(frames));
    o.insert("loops".to_string(), Value::list(loops));
    o.insert("tries".to_string(), Value::list(tries));
    o.insert("marks".to_string(), Value::list(marks));
    json::stringify_snapshot(&Value::map(o))
}

fn items<'v>(o: &'v crate::Map, k: &str) -> Result<&'v [Value], String> {
    o.get(k)
        .and_then(Value::as_list)
        .map(|l| l.items())
        .ok_or_else(|| format!("checkpoint: missing {k}"))
}

fn num(v: Option<&Value>) -> Result<usize, String> {
    match v {
        Some(Value::Int(n)) if *n >= 0 => Ok(*n as usize),
        _ => Err("checkpoint: bad number".into()),
    }
}

fn row(v: &Value, n: usize) -> Result<&[Value], String> {
    v.as_list()
        .map(|l| l.items())
        .filter(|r| r.len() == n)
        .ok_or_else(|| "checkpoint: bad row".into())
}

fn xts_ok(p: &Program, v: &Value, depth: usize) -> bool {
    if depth > json::MAX_DEPTH {
        return false;
    }
    match v {
        Value::Xt(x) => {
            let ok = match p.code.get(x.addr) {
                Some(Op::EnterQ(_, caps)) => caps.len() == x.caps.len(),
                Some(Op::Enter(_)) => x.caps.is_empty(),
                _ => false,
            };
            ok && x.caps.iter().all(|c| xts_ok(p, c, depth + 1))
        }
        Value::List(l) => l.items().iter().all(|c| xts_ok(p, c, depth + 1)),
        Value::Map(m) => m.items().values().all(|c| xts_ok(p, c, depth + 1)),
        _ => true,
    }
}

pub(crate) fn restore<'a>(p: &Program, state: &str, lim: &'a Limits) -> Result<M<'a>, String> {
    let v = json::parse_snapshot(state).map_err(|e| format!("checkpoint: {e}"))?;
    let o = v.as_map().ok_or("checkpoint: not an object")?;
    if o.get("v") != Some(&Value::Int(1)) {
        return Err("checkpoint: unsupported version".into());
    }
    let want = format!("{:016x}", p.hash);
    if o.get("h").map(|h| h.to_string()) != Some(want) {
        return Err("checkpoint is for a different program".into());
    }
    let mut m = M::new(p, lim);
    m.pc = num(o.get("pc"))?;
    m.fuel_used = num(o.get("fuel"))? as u64;
    m.calls = num(o.get("calls"))? as u64;
    m.out = o.get("out").map(|x| x.to_string()).unwrap_or_default();
    m.stack = items(o, "stack")?.to_vec();
    m.locals = items(o, "locals")?.to_vec();
    m.globals = items(o, "globals")?.to_vec();
    for f in items(o, "frames")? {
        let r = row(f, 4)?;
        m.frames.push(Frame {
            ret: num(r.first())?,
            base: num(r.get(1))?,
            loops: num(r.get(2))?,
            tries: num(r.get(3))?,
        });
    }
    for l in items(o, "loops")? {
        let r = row(l, 3)?;
        m.loops.push(match r[0] {
            Value::Int(0) => {
                let (Value::Int(i), Value::Int(lim)) = (&r[1], &r[2]) else {
                    return Err("checkpoint: bad loop".into());
                };
                LoopF::Count { i: *i, lim: *lim }
            }
            _ => {
                let coll = r[1].clone();
                let keys = coll
                    .as_map()
                    .map(|mm| mm.items().keys().cloned().collect::<Vec<_>>());
                let n = match &keys {
                    Some(k) => k.len(),
                    None => coll.as_list().ok_or("checkpoint: bad loop")?.len(),
                };
                let idx = num(r.get(2))?;
                if idx >= n {
                    return Err("checkpoint: bad loop".into());
                }
                LoopF::Each { coll, keys, idx }
            }
        });
    }
    for t in items(o, "tries")? {
        let r = row(t, 6)?;
        m.tries.push(TryF {
            handler: num(r.first())?,
            sp: num(r.get(1))?,
            frames: num(r.get(2))?,
            loops: num(r.get(3))?,
            marks: num(r.get(4))?,
            locals: num(r.get(5))?,
        });
    }
    for k in items(o, "marks")? {
        let r = row(k, 2)?;
        m.marks.push((num(r.first())?, num(r.get(1))? == 1));
    }
    // 结构检查：地址和深度都要说得通，坏的检查点不能把解释器带到奇怪的地方
    let code = p.code.len();
    let bad = m.pc >= code
        || m.globals.len() != p.nglobals
        || m.stack.len() > lim.max_stack
        || m.frames.len() > lim.max_rstack
        || m.frames.iter().any(|f| {
            f.ret >= code
                || f.base > m.locals.len()
                || f.loops > m.loops.len()
                || f.tries > m.tries.len()
        })
        || m.tries.iter().any(|t| {
            t.handler >= code
                || t.sp > m.stack.len()
                || t.frames > m.frames.len()
                || t.loops > m.loops.len()
                || t.marks > m.marks.len()
                || t.locals > m.locals.len()
        })
        || m.marks.iter().any(|(at, _)| *at > m.stack.len());
    if bad {
        return Err("checkpoint: inconsistent state".into());
    }
    // 执行令牌只能指向这个程序里词的开头，捕获的个数要对得上
    for v in m.stack.iter().chain(&m.locals).chain(&m.globals) {
        if !xts_ok(p, v, 0) {
            return Err("checkpoint: bad execution token".into());
        }
    }
    for l in &m.loops {
        if let LoopF::Each { coll, .. } = l {
            if !xts_ok(p, coll, 0) {
                return Err("checkpoint: bad execution token".into());
            }
        }
    }
    // 内存按这次的上限重新算
    m.mem = m.exact_mem();
    if lim.max_mem > 0 && m.mem + m.out.len() > lim.max_mem {
        return Err(OOM.into());
    }
    for v in m.stack.iter().chain(&m.locals).chain(&m.globals) {
        if m.check(v).is_err() {
            return Err("checkpoint: a value exceeds this run's limits".into());
        }
    }
    Ok(m)
}
