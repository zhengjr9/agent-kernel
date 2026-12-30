//! 内置 shell 的文件描述符：管道（有界缓冲，管道的各段并发跑、边写边读）、终端、卷上的文件、
//! here-doc 这样的内存数据、命令替换收集输出的缓冲。
//!
//! 每条命令有自己的描述符表 [`Fds`]（`0` `1` `2`，`n>` 打开更多的），复制一份表时底下的东西是共用的
//! （和 `dup` 一样）：管道的写端全都关掉时读端读到结束，读端关掉时写端写不进去（相当于 SIGPIPE）。
//! 写到卷上的文件先攒在内存里，重定向结束时（以及最后一个描述符关掉时）整个写回去。
use crate::shell_exec::{Ctx, Flow, JobCtl};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// 管道里最多攒这么多字节，写的一方再写就等着
const PIPE_CAP: usize = 64 * 1024;
/// 等的时候隔多久看一眼作业有没有被停掉
const TICK: Duration = Duration::from_millis(20);
/// 命令替换最多收集这么多输出
pub const MAX_CAPTURE: usize = 16 << 20;

#[derive(Default)]
struct PipeSt {
    buf: VecDeque<u8>,
    /// 还开着的写端
    writers: usize,
    /// 读端关了
    reader_gone: bool,
}

/// 一根管道。
#[derive(Default)]
pub struct Pipe {
    m: Mutex<PipeSt>,
    cv: Condvar,
}

/// 管道的写端：最后一个复制品扔掉时关掉。
pub struct WriteEnd(Arc<Pipe>);

/// 管道的读端。
pub struct ReadEnd(Arc<Pipe>);

impl Drop for WriteEnd {
    fn drop(&mut self) {
        let mut s = self.0.m.lock().unwrap();
        s.writers -= 1;
        self.0.cv.notify_all();
    }
}

impl Drop for ReadEnd {
    fn drop(&mut self) {
        let mut s = self.0.m.lock().unwrap();
        s.reader_gone = true;
        s.buf.clear();
        self.0.cv.notify_all();
    }
}

/// 新的管道：(读端, 写端)。
pub fn pipe() -> (Arc<ReadEnd>, Arc<WriteEnd>) {
    let p = Arc::new(Pipe::default());
    p.m.lock().unwrap().writers = 1;
    (Arc::new(ReadEnd(p.clone())), Arc::new(WriteEnd(p)))
}

/// 写失败：读的一方不要了（EPIPE），或者作业被停掉了。
pub enum WErr {
    Pipe,
    Flow(Flow),
}

impl From<Flow> for WErr {
    fn from(f: Flow) -> WErr {
        WErr::Flow(f)
    }
}

/// 非阻塞地读：有数据、暂时没有、已经结束。
pub enum Try {
    Data(Vec<u8>),
    Empty,
    Eof,
}

impl WriteEnd {
    fn write(&self, mut data: &[u8], job: &JobCtl) -> Result<(), WErr> {
        let p = &self.0;
        let gen = job.gen();
        while !data.is_empty() {
            let mut s = p.m.lock().unwrap();
            loop {
                if s.reader_gone {
                    return Err(WErr::Pipe);
                }
                if s.buf.len() < PIPE_CAP {
                    break;
                }
                let (g, _) = p.cv.wait_timeout(s, TICK).unwrap();
                s = g;
                drop(s);
                job.poll(gen)?;
                s = p.m.lock().unwrap();
            }
            let n = (PIPE_CAP - s.buf.len()).min(data.len());
            s.buf.extend(&data[..n]);
            data = &data[n..];
            p.cv.notify_all();
        }
        Ok(())
    }
}

impl ReadEnd {
    /// 读一些（阻塞）；None 是结束了。
    fn read(&self, job: &JobCtl, line: bool) -> Result<Option<Vec<u8>>, Flow> {
        let p = &self.0;
        let gen = job.gen();
        let mut s = p.m.lock().unwrap();
        loop {
            if line {
                if let Some(k) = s.buf.iter().position(|b| *b == b'\n') {
                    let v: Vec<u8> = s.buf.drain(..=k).collect();
                    p.cv.notify_all();
                    return Ok(Some(v));
                }
            } else if !s.buf.is_empty() {
                let v: Vec<u8> = s.buf.drain(..).collect();
                p.cv.notify_all();
                return Ok(Some(v));
            }
            if s.writers == 0 {
                if s.buf.is_empty() {
                    return Ok(None);
                }
                let v: Vec<u8> = s.buf.drain(..).collect();
                return Ok(Some(v));
            }
            let (g, _) = p.cv.wait_timeout(s, TICK).unwrap();
            drop(g);
            job.poll(gen)?;
            s = p.m.lock().unwrap();
        }
    }

    fn try_read(&self, max: usize) -> Try {
        let p = &self.0;
        let mut s = p.m.lock().unwrap();
        if !s.buf.is_empty() {
            let n = s.buf.len().min(max);
            let v: Vec<u8> = s.buf.drain(..n).collect();
            p.cv.notify_all();
            return Try::Data(v);
        }
        if s.writers == 0 {
            Try::Eof
        } else {
            Try::Empty
        }
    }
}

/// 内存里的输入（读进来的文件、here-doc、here-string），读的位置是共用的。
pub struct DataIn {
    data: Vec<u8>,
    pos: Mutex<usize>,
}

impl DataIn {
    pub fn new(data: impl Into<Vec<u8>>) -> Arc<DataIn> {
        Arc::new(DataIn {
            data: data.into(),
            pos: Mutex::new(0),
        })
    }

    fn take(&self, line: bool, max: usize) -> Option<Vec<u8>> {
        let mut p = self.pos.lock().unwrap();
        if *p >= self.data.len() {
            return None;
        }
        let rest = &self.data[*p..];
        let n = if line {
            rest.iter()
                .position(|b| *b == b'\n')
                .map_or(rest.len(), |k| k + 1)
        } else {
            rest.len().min(max)
        };
        *p += n;
        Some(rest[..n].to_vec())
    }
}

/// 写到卷上的文件：攒在内存里，flush 时整个写回去（`>>` 时接在原来的内容后面）。
pub struct FileOut {
    pub path: String,
    ctx: Arc<Ctx>,
    st: Mutex<FileSt>,
}

struct FileSt {
    /// 打开时文件原来的内容（`>>`），`>` 时是空的
    base: String,
    buf: String,
    dirty: bool,
}

impl FileOut {
    /// 打开（`>` 马上清空文件，`>>` 读出原来的内容）。
    pub fn open(ctx: &Arc<Ctx>, path: &str, append: bool) -> Result<Arc<FileOut>, String> {
        let base = if append {
            match ctx.read_file(path) {
                Ok(t) => t,
                Err(e) if e.ends_with("no such file") => String::new(),
                Err(e) => return Err(e),
            }
        } else {
            ctx.write_file(path, "")?;
            String::new()
        };
        Ok(Arc::new(FileOut {
            path: path.into(),
            ctx: ctx.clone(),
            st: Mutex::new(FileSt {
                base,
                buf: String::new(),
                dirty: append,
            }),
        }))
    }

    fn write(&self, text: &str) -> Result<(), WErr> {
        let mut s = self.st.lock().unwrap();
        if s.base.len() + s.buf.len() + text.len() > MAX_CAPTURE {
            return Err(WErr::Pipe);
        }
        s.buf.push_str(text);
        s.dirty = true;
        Ok(())
    }

    /// 写回卷上。
    pub fn flush(&self) -> Result<(), String> {
        let all = {
            let mut s = self.st.lock().unwrap();
            if !s.dirty {
                return Ok(());
            }
            s.dirty = false;
            format!("{}{}", s.base, s.buf)
        };
        self.ctx.write_file(&self.path, &all)
    }
}

impl Drop for FileOut {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// 一个文件描述符指向的东西。
#[derive(Clone)]
pub enum Fd {
    /// 终端（读：一行一行地从终端读；写：标准输出 / 标准错误送到客户端）
    TermIn,
    Term,
    TermErr,
    /// /dev/null
    Null,
    PipeR(Arc<ReadEnd>),
    PipeW(Arc<WriteEnd>),
    File(Arc<FileOut>),
    Data(Arc<DataIn>),
    /// 命令替换收集输出
    Buf(Arc<Mutex<String>>),
}

impl Fd {
    /// 写。
    pub fn write(&self, ctx: &Ctx, job: &JobCtl, text: &str) -> Result<(), WErr> {
        if text.is_empty() {
            return Ok(());
        }
        // 作业挂起着（Ctrl-Z）：写之前停在这里，`yes > /dev/null` 也停得下来
        job.wait_running().map_err(WErr::Flow)?;
        match self {
            Fd::Term => ctx.out(job, false, text, None).map_err(WErr::Flow),
            Fd::TermErr => ctx.out(job, true, text, None).map_err(WErr::Flow),
            Fd::Null => Ok(()),
            Fd::PipeW(w) => w.write(text.as_bytes(), job),
            Fd::File(f) => f.write(text),
            Fd::Buf(b) => {
                let mut b = b.lock().unwrap();
                if b.len() + text.len() > MAX_CAPTURE {
                    return Err(WErr::Pipe);
                }
                b.push_str(text);
                Ok(())
            }
            // 往只读的描述符上写：和 sh 一样报错
            Fd::TermIn | Fd::PipeR(_) | Fd::Data(_) => Err(WErr::Pipe),
        }
    }

    /// 读一些（阻塞到有数据或者结束）；line 时读到换行为止。None 是结束了。
    pub fn read(&self, ctx: &Ctx, job: &JobCtl, line: bool) -> Result<Option<Vec<u8>>, Flow> {
        match self {
            Fd::TermIn => ctx.term_line(job),
            Fd::PipeR(r) => r.read(job, line),
            Fd::Data(d) => Ok(d.take(line, 64 * 1024)),
            Fd::Null | Fd::Term | Fd::TermErr | Fd::PipeW(_) | Fd::File(_) | Fd::Buf(_) => Ok(None),
        }
    }

    /// 非阻塞地读（喂给节点上的程序时用）；终端不在这里读。
    pub fn try_read(&self, max: usize) -> Try {
        match self {
            Fd::PipeR(r) => r.try_read(max),
            Fd::Data(d) => match d.take(false, max) {
                Some(v) => Try::Data(v),
                None => Try::Eof,
            },
            _ => Try::Eof,
        }
    }

    /// 读到结束（过滤命令要全部输入时）。
    pub fn read_all(&self, ctx: &Ctx, job: &JobCtl) -> Result<String, Flow> {
        let mut all = Vec::new();
        while let Some(b) = self.read(ctx, job, false)? {
            all.extend(b);
            if all.len() > MAX_CAPTURE {
                break;
            }
        }
        Ok(String::from_utf8_lossy(&all).into_owned())
    }

    pub fn is_term(&self) -> bool {
        matches!(self, Fd::Term | Fd::TermErr | Fd::TermIn)
    }
}

/// 一条命令的描述符表。
#[derive(Clone)]
pub struct Fds(pub BTreeMap<u32, Fd>);

impl Fds {
    /// 终端上的 0 1 2。
    pub fn term() -> Fds {
        Fds(BTreeMap::from([
            (0, Fd::TermIn),
            (1, Fd::Term),
            (2, Fd::TermErr),
        ]))
    }

    pub fn get(&self, n: u32) -> Option<&Fd> {
        self.0.get(&n)
    }

    pub fn set(&mut self, n: u32, f: Fd) {
        self.0.insert(n, f);
    }

    pub fn close(&mut self, n: u32) {
        self.0.remove(&n);
    }
}
