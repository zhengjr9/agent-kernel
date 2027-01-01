//! 解释器：栈、调用帧、循环、异常处理和燃料。
use crate::value::{shared_ref, value_size, REF_SIZE};
use crate::words;
use crate::{Exec, Host, Limits, Op, Program, Tool, Value, OOM, TICK_EVERY};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// 执行中出的错：`try` 能接住的（值是错误映射），和接不住的（燃料、内存、取消）。
pub(crate) enum Fault {
    Catch(Value),
    Fatal(String),
}

impl From<String> for Fault {
    fn from(s: String) -> Fault {
        Fault::Catch(Value::error("vm", &s))
    }
}
impl From<&str> for Fault {
    fn from(s: &str) -> Fault {
        Fault::Catch(Value::error("vm", s))
    }
}

pub(crate) type R<T> = Result<T, Fault>;

#[derive(Debug, Clone)]
pub(crate) struct Frame {
    pub ret: usize,
    /// 这一层命名值在 `locals` 里的起点
    pub base: usize,
    /// 进入时循环栈、异常栈的深度：返回时截回去（`exit` 跳出循环或 try 块）
    pub loops: usize,
    pub tries: usize,
}

#[derive(Debug, Clone)]
pub(crate) enum LoopF {
    Count {
        i: i64,
        lim: i64,
    },
    /// `for`：容器和下标（映射按键遍历，键的快照在 keys 里）
    Each {
        coll: Value,
        keys: Option<Vec<String>>,
        idx: usize,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct TryF {
    pub handler: usize,
    pub sp: usize,
    pub frames: usize,
    pub loops: usize,
    pub marks: usize,
    pub locals: usize,
}

pub(crate) struct M<'a> {
    pub stack: Vec<Value>,
    pub frames: Vec<Frame>,
    pub locals: Vec<Value>,
    pub globals: Vec<Value>,
    pub loops: Vec<LoopF>,
    pub tries: Vec<TryF>,
    /// `[` / `{` 记下的栈位置（true 是映射）
    pub marks: Vec<(usize, bool)>,
    pub out: String,
    pub pc: usize,
    pub fuel_used: u64,
    pub lim: &'a Limits,
    pub mem: usize,
    /// 已经调用过的工具次数（检查点里有，宿主据此给每次调用编号）
    pub calls: u64,
}

impl<'a> M<'a> {
    pub fn new(p: &Program, lim: &'a Limits) -> M<'a> {
        M {
            stack: Vec::new(),
            frames: Vec::new(),
            locals: Vec::new(),
            globals: alloc::vec![Value::Int(0); p.nglobals],
            loops: Vec::new(),
            tries: Vec::new(),
            marks: Vec::new(),
            out: String::new(),
            pc: p.entry,
            fuel_used: 0,
            lim,
            mem: p.nglobals * 16,
            calls: 0,
        }
    }

    pub fn init(&mut self, init: Vec<Value>) -> Result<(), String> {
        for v in init {
            if let Err(f) = self.push(v) {
                return Err(fault_message(f));
            }
        }
        Ok(())
    }

    pub fn finish(self, result: Result<(), String>) -> Exec {
        Exec {
            result,
            out: self.out,
            fuel_used: self.fuel_used,
            stack: self.stack,
        }
    }

    // ------------------------------------------------------------ 栈和内存

    pub fn charge(&mut self, n: usize) -> R<()> {
        self.charge_for(n, None)
    }
    /// 一个值要放进栈、命名值或循环里（还没放进去）
    pub fn charge_value(&mut self, v: &Value) -> R<()> {
        self.charge_for(value_size(v), Some(v))
    }
    fn charge_for(&mut self, n: usize, pending: Option<&Value>) -> R<()> {
        self.mem += n;
        if self.lim.max_mem > 0 && self.mem + self.out.len() > self.lim.max_mem {
            // 平时按每个引用一份估算（偏多）；快超了的时候精确地数一遍：同一个列表 / 映射被几个地方
            // 引用（`dup`、命名值、`for` 的容器、捕获）只算一份
            self.mem = match pending {
                Some(v) => self.exact_mem_with(Some(v)),
                None => self.exact_mem() + n,
            };
            if self.mem + self.out.len() > self.lim.max_mem {
                return Err(Fault::Fatal(OOM.into()));
            }
        }
        Ok(())
    }
    /// 一个值不再被这里引用：它是最后一个引用时内容才真的放掉，否则只少一个引用的开销
    pub fn uncharge(&mut self, v: &Value) {
        let n = if shared_ref(v) {
            REF_SIZE
        } else {
            value_size(v)
        };
        self.mem = self.mem.saturating_sub(n);
    }
    /// 精确的内存：栈、命名值、`for` 的容器，同一个容器（按地址）只算一次，再引用一次只算引用的开销。
    /// 嵌套在别的容器里的共享按各自的容器算（偏多，不会少算）
    pub fn exact_mem(&self) -> usize {
        self.exact_mem_with(None)
    }
    fn exact_mem_with(&self, pending: Option<&Value>) -> usize {
        let mut seen = alloc::collections::BTreeSet::new();
        let mut total = 0usize;
        let mut add = |v: &Value| {
            let ptr = match v {
                Value::List(l) => Some(alloc::sync::Arc::as_ptr(l) as *const u8 as usize),
                Value::Map(m) => Some(alloc::sync::Arc::as_ptr(m) as *const u8 as usize),
                Value::Xt(x) => Some(alloc::sync::Arc::as_ptr(x) as *const u8 as usize),
                _ => None,
            };
            total += match ptr {
                Some(p) if !seen.insert(p) => REF_SIZE,
                _ => value_size(v),
            };
        };
        for v in self.stack.iter().chain(&self.locals).chain(&self.globals) {
            add(v);
        }
        for l in &self.loops {
            if let LoopF::Each { coll, .. } = l {
                add(coll);
            }
        }
        if let Some(v) = pending {
            add(v);
        }
        total
    }
    /// 新值要满足的上限：字符串长度、容器大小
    pub fn check(&self, v: &Value) -> R<()> {
        match v {
            Value::Str(s) if s.len() > self.lim.max_str => Err("string too long".into()),
            Value::List(l) if l.len() > self.lim.max_items => Err("list too long".into()),
            Value::Map(m) if m.len() > self.lim.max_items => Err("map too large".into()),
            _ => Ok(()),
        }
    }
    pub fn push(&mut self, v: Value) -> R<()> {
        if self.stack.len() >= self.lim.max_stack {
            return Err("stack overflow".into());
        }
        self.check(&v)?;
        self.charge_value(&v)?;
        self.stack.push(v);
        Ok(())
    }
    pub fn pop(&mut self) -> R<Value> {
        let v = self.stack.pop().ok_or("stack underflow")?;
        self.uncharge(&v);
        Ok(v)
    }
    pub fn pop_int(&mut self) -> R<i64> {
        match self.pop()? {
            Value::Int(n) => Ok(n),
            v => Err(format!("expected integer, got {}", v.type_name()).into()),
        }
    }
    pub fn pop_str(&mut self) -> R<String> {
        match self.pop()? {
            Value::Str(s) => Ok(s),
            v => Err(format!("expected string, got {}", v.type_name()).into()),
        }
    }
    pub fn need(&self, n: usize) -> R<()> {
        if self.stack.len() < n {
            return Err("stack underflow".into());
        }
        Ok(())
    }
    pub fn write(&mut self, s: &str) -> R<()> {
        if self.out.len() + s.len() > self.lim.max_out {
            return Err("output limit exceeded".into());
        }
        self.out.push_str(s);
        self.charge(0)
    }
    /// 按处理的数据量多扣燃料（大字符串、大容器上的操作）
    pub fn burn(&mut self, units: usize) -> R<()> {
        self.fuel_used += (units / 64) as u64;
        if self.fuel_used > self.lim.fuel {
            return Err(Fault::Fatal("out of fuel".into()));
        }
        Ok(())
    }

    fn truncate_stack(&mut self, n: usize) {
        while self.stack.len() > n {
            if let Some(v) = self.stack.pop() {
                self.uncharge(&v);
            }
        }
    }
    fn truncate_locals(&mut self, n: usize) {
        while self.locals.len() > n {
            if let Some(v) = self.locals.pop() {
                self.uncharge(&v);
            }
        }
    }
    fn truncate_loops(&mut self, n: usize) {
        while self.loops.len() > n {
            if let Some(LoopF::Each { coll, .. }) = self.loops.pop() {
                self.uncharge(&coll);
            }
        }
    }

    fn set_slot(&mut self, global: bool, i: usize, v: Value) -> R<()> {
        self.charge_value(&v)?;
        let slot = if global {
            self.globals.get_mut(i)
        } else {
            let base = self.frames.last().map(|f| f.base).unwrap_or(0);
            self.locals.get_mut(base + i)
        };
        let slot = slot.ok_or("bad variable slot")?;
        let old = core::mem::replace(slot, v);
        self.uncharge(&old);
        Ok(())
    }

    // ------------------------------------------------------------ 主循环

    pub fn exec(&mut self, p: &Program, host: &mut dyn Host) -> Result<(), String> {
        self.exec_fault(p, host).map_err(fault_message)
    }

    /// 同上，没接住的错误原样返回（`par` 的线要把可接的错误带回去）
    pub fn exec_fault(&mut self, p: &Program, host: &mut dyn Host) -> R<()> {
        loop {
            match self.steps(p, host) {
                Ok(()) => return Ok(()),
                Err(Fault::Fatal(e)) => return Err(Fault::Fatal(e)),
                Err(Fault::Catch(v)) => match self.tries.pop() {
                    Some(t) => {
                        // 回到 try 时的样子，错误值放在栈顶，跳到 catch
                        self.truncate_stack(t.sp);
                        self.frames.truncate(t.frames);
                        self.truncate_locals(t.locals);
                        self.truncate_loops(t.loops);
                        self.marks.truncate(t.marks);
                        self.pc = t.handler;
                        if let Err(f) = self.push(v) {
                            return Err(f);
                        }
                    }
                    None => return Err(Fault::Catch(v)),
                },
            }
        }
    }

    fn steps(&mut self, p: &Program, host: &mut dyn Host) -> R<()> {
        loop {
            let op = p.code.get(self.pc).ok_or("pc out of range")?;
            self.fuel_used += if matches!(op, Op::Tool(_)) {
                TOOL_FUEL
            } else {
                1
            };
            if self.fuel_used > self.lim.fuel {
                return Err(Fault::Fatal("out of fuel".into()));
            }
            if self.fuel_used % TICK_EVERY == 0 {
                host.flush(&self.out);
                host.mem_usage(crate::MemUsage {
                    used: (self.mem + self.out.len()) as u64,
                    ..Default::default()
                });
                host.tick();
                if let Some(why) = host.cancelled() {
                    return Err(Fault::Fatal(why));
                }
            }
            self.pc += 1;
            match op {
                Op::Lit(v) => self.push(v.clone())?,
                Op::B(b) => words::apply(*b, self, host)?,
                Op::Jz(t) => {
                    if !self.pop()?.truthy() {
                        self.pc = *t;
                    }
                }
                Op::Jmp(t) => self.pc = *t,
                Op::Call(t) => self.enter_frame(*t)?,
                Op::Enter(n) => {
                    self.charge(16 * n)?;
                    for _ in 0..*n {
                        self.locals.push(Value::Int(0));
                    }
                }
                Op::Ret => {
                    let f = self.frames.pop().ok_or("return stack underflow")?;
                    self.truncate_locals(f.base);
                    self.truncate_loops(f.loops);
                    self.tries.truncate(f.tries);
                    self.pc = f.ret;
                }
                Op::LGet(i) | Op::GGet(i) => {
                    let v = if matches!(op, Op::GGet(_)) {
                        self.globals.get(*i)
                    } else {
                        let base = self.frames.last().map(|f| f.base).unwrap_or(0);
                        self.locals.get(base + i)
                    };
                    let v = v.cloned().ok_or("bad variable slot")?;
                    self.push(v)?
                }
                Op::LSet(i) | Op::GSet(i) => {
                    let v = self.pop()?;
                    self.set_slot(matches!(op, Op::GSet(_)), *i, v)?
                }
                Op::Do(exit) => {
                    let start = self.pop_int()?;
                    let limit = self.pop_int()?;
                    if self.loops.len() >= self.lim.max_rstack {
                        return Err("loop depth exceeded".into());
                    }
                    if start >= limit {
                        self.pc = *exit;
                    } else {
                        self.loops.push(LoopF::Count {
                            i: start,
                            lim: limit,
                        });
                    }
                }
                Op::Loop(body) => match self.loops.last_mut() {
                    Some(LoopF::Count { i, lim }) => {
                        *i += 1;
                        if *i < *lim {
                            self.pc = *body;
                        } else {
                            self.loops.pop();
                        }
                    }
                    _ => return Err("'loop' without 'do'".into()),
                },
                Op::I => {
                    let i = match self.loops.last().ok_or("'i' outside loop")? {
                        LoopF::Count { i, .. } => *i,
                        LoopF::Each { idx, .. } => *idx as i64,
                    };
                    self.push(Value::Int(i))?
                }
                Op::For(exit) => {
                    let coll = self.pop()?;
                    if self.loops.len() >= self.lim.max_rstack {
                        return Err("loop depth exceeded".into());
                    }
                    let (coll, keys) = match coll {
                        Value::List(_) => (coll, None),
                        Value::Map(ref m) => {
                            let keys: Vec<String> = m.items().keys().cloned().collect();
                            (coll, Some(keys))
                        }
                        Value::Str(s) => (
                            Value::list(s.chars().map(|c| Value::Str(c.to_string())).collect()),
                            None,
                        ),
                        other => {
                            return Err(format!(
                                "'for' needs a list, map or string, got {}",
                                other.type_name()
                            )
                            .into())
                        }
                    };
                    let n = match &keys {
                        Some(k) => k.len(),
                        None => coll.as_list().map(|l| l.len()).unwrap_or(0),
                    };
                    if n == 0 {
                        self.pc = *exit;
                    } else {
                        self.charge_value(&coll)?;
                        self.loops.push(LoopF::Each { coll, keys, idx: 0 });
                        self.push_item()?;
                    }
                }
                Op::Next(body) => {
                    let more = match self.loops.last_mut() {
                        Some(LoopF::Each { coll, keys, idx }) => {
                            *idx += 1;
                            let n = match keys {
                                Some(k) => k.len(),
                                None => coll.as_list().map(|l| l.len()).unwrap_or(0),
                            };
                            *idx < n
                        }
                        _ => return Err("'next' without 'for'".into()),
                    };
                    if more {
                        self.pc = *body;
                        self.push_item()?;
                    } else {
                        let n = self.loops.len() - 1;
                        self.truncate_loops(n);
                    }
                }
                Op::Try(h) => {
                    if self.tries.len() >= self.lim.max_rstack {
                        return Err("try depth exceeded".into());
                    }
                    self.tries.push(TryF {
                        handler: *h,
                        sp: self.stack.len(),
                        frames: self.frames.len(),
                        loops: self.loops.len(),
                        marks: self.marks.len(),
                        locals: self.locals.len(),
                    });
                }
                Op::EndTry => {
                    self.tries.pop();
                }
                Op::Mark(map) => {
                    if self.marks.len() >= self.lim.max_rstack {
                        return Err("too many nested '[' / '{'".into());
                    }
                    self.marks.push((self.stack.len(), *map))
                }
                Op::MkList | Op::MkMap => {
                    let want_map = matches!(op, Op::MkMap);
                    let (at, is_map) = self.marks.pop().ok_or(if want_map {
                        "'}' without '{'"
                    } else {
                        "']' without '['"
                    })?;
                    if is_map != want_map {
                        return Err("mismatched brackets".into());
                    }
                    if at > self.stack.len() {
                        return Err("stack underflow inside brackets".into());
                    }
                    let items = self.stack.split_off(at);
                    for v in &items {
                        self.mem = self.mem.saturating_sub(value_size(v));
                    }
                    let v = if want_map {
                        if items.len() % 2 != 0 {
                            return Err("'{ }' needs key value pairs".into());
                        }
                        let mut m = alloc::collections::BTreeMap::new();
                        let mut it = items.into_iter();
                        while let (Some(k), Some(v)) = (it.next(), it.next()) {
                            m.insert(k.to_string(), v);
                        }
                        Value::map(m)
                    } else {
                        Value::list(items)
                    };
                    self.push(v)?
                }
                Op::Tool(t) => self.tool(*t, p, host)?,
                Op::Halt => return Ok(()),
                Op::EnterQ(n, caps) => {
                    // 捕获的值在栈顶（按 caps 的顺序压的）
                    self.need(caps.len())?;
                    let vals = self.stack.split_off(self.stack.len() - caps.len());
                    self.charge(16 * n)?;
                    let base = self.locals.len();
                    for _ in 0..*n {
                        self.locals.push(Value::Int(0));
                    }
                    for (slot, v) in caps.iter().zip(vals) {
                        // 值从栈上挪到命名值里：内存不变（栈上的那份已经算过了），换掉的 0 不算
                        let old = core::mem::replace(&mut self.locals[base + slot], v);
                        self.mem = self.mem.saturating_sub(value_size(&old));
                    }
                }
                Op::MkXt(addr, n) => {
                    self.need(*n)?;
                    let caps = self.stack.split_off(self.stack.len() - n);
                    for v in &caps {
                        self.mem = self.mem.saturating_sub(value_size(v));
                    }
                    let xt = crate::value::Xt { addr: *addr, caps };
                    self.push(Value::Xt(alloc::sync::Arc::new(xt)))?
                }
                Op::Exec => {
                    let xt = match self.pop()? {
                        Value::Xt(x) => x,
                        v => {
                            return Err(format!(
                                "'execute' needs an execution token ([: … ;] or ' word), got {}",
                                v.type_name()
                            )
                            .into())
                        }
                    };
                    self.call_xt(p, &xt)?
                }
                Op::Par => self.par(p, host)?,
                Op::Recurse(start) => {
                    // 匿名词调自己：把这一层捕获的值（现在的值）再传进去
                    let Some(Op::EnterQ(_, caps)) = p.code.get(*start) else {
                        return Err("bad recurse".into());
                    };
                    let base = self.frames.last().map(|f| f.base).unwrap_or(0);
                    for slot in caps {
                        let v = self.locals.get(base + slot).cloned().ok_or("bad slot")?;
                        self.push(v)?;
                    }
                    self.enter_frame(*start)?
                }
            }
        }
    }

    fn enter_frame(&mut self, t: usize) -> R<()> {
        if self.frames.len() >= self.lim.max_rstack {
            return Err("call depth exceeded".into());
        }
        self.frames.push(Frame {
            ret: self.pc,
            base: self.locals.len(),
            loops: self.loops.len(),
            tries: self.tries.len(),
        });
        self.pc = t;
        Ok(())
    }

    /// 调用执行令牌：捕获的值压栈（匿名词开头的 `EnterQ` 取走），然后像普通的词一样进去
    fn call_xt(&mut self, p: &Program, xt: &crate::value::Xt) -> R<()> {
        match p.code.get(xt.addr) {
            Some(Op::EnterQ(_, caps)) if caps.len() == xt.caps.len() => {}
            Some(Op::Enter(_)) if xt.caps.is_empty() => {}
            _ => return Err("bad execution token".into()),
        }
        for v in &xt.caps {
            self.push(v.clone())?;
        }
        self.enter_frame(xt.addr)
    }

    /// `par` ( [xt …] -- [结果 …] )：每个执行令牌是一条线，宿主并发跑（见 [`Host::par`]），
    /// 不并发的宿主上按顺序跑。结果按线的顺序；有线没接住错误时 `par` 抛出第一条（按顺序）线的错误，
    /// 接不住的错误（燃料、内存、取消）直接结束程序。线的输出按顺序接到后面。
    /// 燃料：每条线最多用 `par` 开始时剩下的燃料，结束后加起来扣，超了是 out of fuel。
    fn par(&mut self, p: &Program, host: &mut dyn Host) -> R<()> {
        let items = match self.pop()? {
            Value::List(l) => l.items().to_vec(),
            v => {
                return Err(format!(
                    "'par' needs a list of execution tokens, got {}",
                    v.type_name()
                )
                .into())
            }
        };
        if items.len() > crate::MAX_LANES {
            return Err(format!("'par' runs at most {} lanes", crate::MAX_LANES).into());
        }
        let mut lanes = Vec::new();
        for (index, v) in items.into_iter().enumerate() {
            let xt = match v {
                Value::Xt(x) => x,
                v => {
                    return Err(format!(
                        "'par' needs execution tokens ([: … ;] or ' word), got {}",
                        v.type_name()
                    )
                    .into())
                }
            };
            match p.code.get(xt.addr) {
                Some(Op::EnterQ(_, caps)) if caps.len() == xt.caps.len() => {}
                Some(Op::Enter(_)) if xt.caps.is_empty() => {}
                _ => return Err("bad execution token".into()),
            }
            lanes.push(crate::Lane {
                index,
                xt,
                globals: self.globals.clone(),
            });
        }
        let left = self.lim.fuel.saturating_sub(self.fuel_used);
        let lim = Limits {
            fuel: left,
            max_out: self.lim.max_out.saturating_sub(self.out.len()),
            max_mem: if self.lim.max_mem > 0 {
                self.lim
                    .max_mem
                    .saturating_sub(self.mem + self.out.len())
                    .max(1)
            } else {
                0
            },
            ..*self.lim
        };
        host.flush(&self.out);
        let outs = match host.par(p, &lanes, &lim) {
            Some(o) if o.len() == lanes.len() => o,
            Some(_) => {
                return Err(Fault::Fatal(
                    "par: host returned the wrong number of lanes".into(),
                ))
            }
            None => lanes.iter().map(|l| run_lane(p, l, &lim, host)).collect(),
        };
        let mut results = Vec::new();
        let mut first: Option<Fault> = None;
        let mut fuel = 0u64;
        for o in outs {
            fuel = fuel.saturating_add(o.fuel_used);
            self.write(&o.out)?;
            match o.result {
                Ok(v) => results.push(v),
                Err(crate::LaneError::Fatal(e)) => return Err(Fault::Fatal(e)),
                Err(crate::LaneError::Catch(v)) => {
                    if first.is_none() {
                        first = Some(Fault::Catch(v));
                    }
                    results.push(Value::Null);
                }
            }
        }
        self.fuel_used = self.fuel_used.saturating_add(fuel);
        if self.fuel_used > self.lim.fuel {
            return Err(Fault::Fatal("out of fuel".into()));
        }
        if let Some(f) = first {
            return Err(f);
        }
        self.push(Value::list(results))?;
        // 像工具调用一样：par 做完是一个检查点（线里不做检查点，恢复时整个 par 重跑，
        // 线里有副作用的调用按各自的幂等键去重）
        if host.wants_checkpoint() {
            host.checkpoint(crate::snapshot::save(p, self));
        }
        Ok(())
    }

    /// `for` 当前这一项压栈：列表是元素，映射是键和值
    fn push_item(&mut self) -> R<()> {
        let (a, b) = match self.loops.last() {
            Some(LoopF::Each { coll, keys, idx }) => match (coll, keys) {
                (Value::Map(m), Some(k)) => {
                    let key = k[*idx].clone();
                    let v = m.get(&key).cloned().unwrap_or(Value::Int(0));
                    (Value::Str(key), Some(v))
                }
                (Value::List(l), _) => (l.items()[*idx].clone(), None),
                _ => return Err("bad loop".into()),
            },
            _ => return Err("bad loop".into()),
        };
        self.push(a)?;
        if let Some(b) = b {
            self.push(b)?;
        }
        Ok(())
    }

    fn tool(&mut self, t: Tool, p: &Program, host: &mut dyn Host) -> R<()> {
        let n = t.arity();
        self.need(n)?;
        let args = self.stack.split_off(self.stack.len() - n);
        for a in &args {
            self.uncharge(a);
        }
        // 工具可能要等（stdin、网络、模型）：先把已有的输出交给宿主
        host.flush(&self.out);
        // 工具调用可能要等很久（sleep、网络）：先报一下现在用了多少内存
        host.mem_usage(crate::MemUsage {
            used: (self.mem + self.out.len()) as u64,
            ..Default::default()
        });
        self.calls += 1;
        match host.call(t, args) {
            Ok(Some(v)) => self.push(v)?,
            Ok(None) => {}
            Err(e) => {
                if let Some(why) = host.cancelled() {
                    return Err(Fault::Fatal(why));
                }
                let mut err = Value::error("tool", &e);
                if let Value::Map(m) = &mut err {
                    alloc::sync::Arc::make_mut(m).insert("tool".into(), Value::str(t.name()));
                }
                return Err(Fault::Catch(err));
            }
        }
        if host.wants_checkpoint() {
            host.checkpoint(crate::snapshot::save(p, self));
        }
        Ok(())
    }
}

const TOOL_FUEL: u64 = 10;

/// 跑一条 `par` 的线：新的虚拟机，命名值是拷贝，执行令牌返回到程序末尾的 Halt。
pub(crate) fn run_lane(
    p: &Program,
    lane: &crate::Lane,
    lim: &Limits,
    host: &mut dyn Host,
) -> crate::LaneOut {
    let mut m = M::new(p, lim);
    m.globals = lane.globals.clone();
    m.mem = m.exact_mem();
    // 程序最后一条是 Halt（compile 加的）：执行令牌返回到那里就停
    m.pc = p.code.len().saturating_sub(1);
    let r = match m.call_xt(p, &lane.xt).and_then(|()| m.exec_fault(p, host)) {
        Ok(()) => Ok(()),
        Err(Fault::Catch(v)) => Err(crate::LaneError::Catch(v)),
        Err(Fault::Fatal(e)) => Err(crate::LaneError::Fatal(e)),
    };
    let result = r.map(|()| m.stack.last().cloned().unwrap_or(Value::Null));
    crate::LaneOut {
        result,
        out: core::mem::take(&mut m.out),
        fuel_used: m.fuel_used,
    }
}

/// 没接住的错误变成任务的错误信息（和以前的格式一样：工具错误是 `工具: 原因`）。
pub(crate) fn fault_message(f: Fault) -> String {
    match f {
        Fault::Fatal(s) => s,
        Fault::Catch(v) => {
            let m = v.as_map();
            let get = |k: &str| m.and_then(|m| m.get(k)).map(|x| x.to_string());
            match (get("kind").as_deref(), get("error"), get("tool")) {
                (Some("tool"), Some(e), Some(t)) => format!("{t}: {e}"),
                (Some("vm"), Some(e), _) => e,
                (_, Some(e), _) if v.is_error() => format!("uncaught error: {e}"),
                _ => format!("uncaught error: {v}"),
            }
        }
    }
}
