//! 信号：编号、默认动作、处理函数的信号帧（`rt_sigframe`，和 Linux x86_64 的布局一样，
//! glibc / musl 的 `sa_restorer` 调 `rt_sigreturn` 时内核按同样的布局读回来）、等待状态的编码。
//!
//! 信号帧（从低地址往高）：`pretcode`（处理函数返回到的地址，就是 `sa_restorer`）、`ucontext`
//! （`uc_flags`、`uc_link`、`uc_stack`、`uc_mcontext`（`sigcontext`）、`uc_sigmask`）、`siginfo`（128 字节）；
//! x87/SSE 状态（`fxsave` 的 512 字节，64 字节对齐）放在帧上面，`sigcontext.fpstate` 指着它。
use alloc::vec::Vec;

pub const SIGHUP: u32 = 1;
pub const SIGINT: u32 = 2;
pub const SIGQUIT: u32 = 3;
pub const SIGILL: u32 = 4;
pub const SIGTRAP: u32 = 5;
pub const SIGABRT: u32 = 6;
pub const SIGBUS: u32 = 7;
pub const SIGFPE: u32 = 8;
pub const SIGKILL: u32 = 9;
pub const SIGUSR1: u32 = 10;
pub const SIGSEGV: u32 = 11;
pub const SIGUSR2: u32 = 12;
pub const SIGPIPE: u32 = 13;
pub const SIGALRM: u32 = 14;
pub const SIGTERM: u32 = 15;
pub const SIGCHLD: u32 = 17;
pub const SIGCONT: u32 = 18;
pub const SIGSTOP: u32 = 19;
pub const SIGTSTP: u32 = 20;
pub const SIGTTIN: u32 = 21;
pub const SIGTTOU: u32 = 22;
pub const SIGURG: u32 = 23;
pub const SIGWINCH: u32 = 28;
pub const NSIG: u32 = 64;

pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

pub const SA_NOCLDSTOP: u64 = 1;
pub const SA_NOCLDWAIT: u64 = 2;
pub const SA_SIGINFO: u64 = 4;
pub const SA_ONSTACK: u64 = 0x0800_0000;
pub const SA_RESTART: u64 = 0x1000_0000;
pub const SA_NODEFER: u64 = 0x4000_0000;
pub const SA_RESETHAND: u64 = 0x8000_0000;
pub const SA_RESTORER: u64 = 0x0400_0000;

pub const SS_ONSTACK: u32 = 1;
pub const SS_DISABLE: u32 = 2;

/// siginfo 的 si_code
pub const SI_USER: i32 = 0;
pub const SI_KERNEL: i32 = 0x80;
pub const SI_TKILL: i32 = -6;
pub const SEGV_MAPERR: i32 = 1;
pub const SEGV_ACCERR: i32 = 2;
/// SIGBUS 的 si_code：不存在的物理地址（映射的文件末尾以后）
pub const BUS_ADRERR: i32 = 2;
pub const CLD_EXITED: i32 = 1;
pub const CLD_KILLED: i32 = 2;
pub const CLD_STOPPED: i32 = 5;
pub const CLD_CONTINUED: i32 = 6;
/// wait4 的状态：被信号停下（WIFSTOPPED、WSTOPSIG）
pub const fn stop_status(sig: u32) -> i32 {
    ((sig as i32) << 8) | 0x7f
}
/// wait4 的状态：继续运行了（WIFCONTINUED）
pub const CONTINUED_STATUS: i32 = 0xffff;

/// 信号在 sigset 里的位
pub const fn bit(sig: u32) -> u64 {
    1u64 << (sig - 1)
}

/// 屏蔽不了、也不能装处理函数的信号
pub const UNBLOCKABLE: u64 = bit(SIGKILL) | bit(SIGSTOP);

/// 一个信号的处理方式（`struct sigaction` 的内核版：handler、flags、restorer、mask）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Action {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}

impl Action {
    /// `rt_sigaction` 的用户结构（32 字节）
    pub fn from_bytes(b: &[u8]) -> Action {
        let q = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
        Action {
            handler: q(0),
            flags: q(1),
            restorer: q(2),
            mask: q(3),
        }
    }
    pub fn to_bytes(&self) -> [u8; 32] {
        let mut b = [0u8; 32];
        for (i, v) in [self.handler, self.flags, self.restorer, self.mask]
            .iter()
            .enumerate()
        {
            b[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
        }
        b
    }
}

/// 默认动作
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Default {
    /// 结束进程（整个线程组）
    Terminate,
    /// 什么也不做（SIGCHLD、SIGCONT、SIGURG、SIGWINCH）
    Ignore,
    /// 停下（SIGSTOP、SIGTSTP、SIGTTIN、SIGTTOU）：整个进程停到 SIGCONT
    Stop,
}

pub fn default_action(sig: u32) -> Default {
    match sig {
        SIGCHLD | SIGCONT | SIGURG | SIGWINCH => Default::Ignore,
        SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => Default::Stop,
        _ => Default::Terminate,
    }
}

/// 处理方式落到实处是什么
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    Ignore,
    Terminate,
    Handler,
    /// 作业控制的停止（默认动作是停的信号）
    Stop,
}

pub fn disposition(sig: u32, a: &Action) -> Disposition {
    if sig == SIGKILL {
        return Disposition::Terminate;
    }
    // SIGSTOP 和 SIGKILL 一样不能捕获、不能忽略
    if sig == SIGSTOP {
        return Disposition::Stop;
    }
    match a.handler {
        SIG_IGN => Disposition::Ignore,
        SIG_DFL => match default_action(sig) {
            Default::Terminate => Disposition::Terminate,
            Default::Stop => Disposition::Stop,
            Default::Ignore => Disposition::Ignore,
        },
        _ => Disposition::Handler,
    }
}

/// 挂起的信号里先投递哪一个：编号小的先（和 Linux 一样，同步信号 SIGSEGV 之类排在前面）
pub fn first(set: u64) -> Option<u32> {
    (set != 0).then(|| set.trailing_zeros() + 1)
}

/// wait4 的状态：正常退出 `code << 8`，被信号结束是信号号
pub fn exit_status(code: i32) -> i32 {
    (code & 0xff) << 8
}
pub fn signal_status(sig: u32) -> i32 {
    sig as i32 & 0x7f
}

/// 用户态的通用寄存器（sigcontext 里的那部分），按 Linux sigcontext 的顺序
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Regs {
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub rdx: u64,
    pub rax: u64,
    pub rcx: u64,
    pub rsp: u64,
    pub rip: u64,
    pub rflags: u64,
}

impl Regs {
    fn words(&self) -> [u64; 18] {
        [
            self.r8,
            self.r9,
            self.r10,
            self.r11,
            self.r12,
            self.r13,
            self.r14,
            self.r15,
            self.rdi,
            self.rsi,
            self.rbp,
            self.rbx,
            self.rdx,
            self.rax,
            self.rcx,
            self.rsp,
            self.rip,
            self.rflags,
        ]
    }
    fn from_words(w: &[u64]) -> Regs {
        Regs {
            r8: w[0],
            r9: w[1],
            r10: w[2],
            r11: w[3],
            r12: w[4],
            r13: w[5],
            r14: w[6],
            r15: w[7],
            rdi: w[8],
            rsi: w[9],
            rbp: w[10],
            rbx: w[11],
            rdx: w[12],
            rax: w[13],
            rcx: w[14],
            rsp: w[15],
            rip: w[16],
            rflags: w[17],
        }
    }
}

/// siginfo 里内核填的部分
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Info {
    pub signo: u32,
    pub code: i32,
    /// 发信号的进程（kill）或者退出的子进程（SIGCHLD）
    pub pid: u32,
    pub uid: u32,
    /// SIGCHLD 的退出码 / 信号
    pub status: i32,
    /// SIGSEGV / SIGBUS 的出错地址
    pub addr: u64,
}

impl Info {
    pub fn to_bytes(&self) -> [u8; 128] {
        let mut b = [0u8; 128];
        b[0..4].copy_from_slice(&self.signo.to_le_bytes());
        b[8..12].copy_from_slice(&self.code.to_le_bytes());
        match self.signo {
            SIGSEGV | SIGBUS | SIGILL | SIGFPE | SIGTRAP if self.code > 0 => {
                b[16..24].copy_from_slice(&self.addr.to_le_bytes());
            }
            _ => {
                b[16..20].copy_from_slice(&self.pid.to_le_bytes());
                b[20..24].copy_from_slice(&self.uid.to_le_bytes());
                if self.signo == SIGCHLD {
                    b[24..28].copy_from_slice(&self.status.to_le_bytes());
                }
            }
        }
        b
    }
}

/// 帧的各部分在 `pretcode` 之后的偏移
const UC: usize = 8;
const UC_STACK: usize = UC + 16;
const UC_MCONTEXT: usize = UC + 40;
const MC_SEG: usize = UC_MCONTEXT + 18 * 8;
const MC_ERR: usize = MC_SEG + 8;
const MC_OLDMASK: usize = MC_ERR + 16;
const MC_CR2: usize = MC_OLDMASK + 8;
const MC_FPSTATE: usize = MC_CR2 + 8;
const UC_SIGMASK: usize = UC_MCONTEXT + 256;
const INFO: usize = UC_SIGMASK + 8;
/// 整个帧（pretcode + ucontext + siginfo）的大小
pub const FRAME: usize = INFO + 128;
pub const FPSTATE: usize = 512;

/// 建好的信号帧：写到用户栈 `frame` 处的字节（帧和它上面的 x87/SSE 状态），以及进处理函数时的 rsp
pub struct Built {
    pub frame: u64,
    pub bytes: Vec<u8>,
    /// rdi = 信号，rsi = &siginfo，rdx = &ucontext
    pub info: u64,
    pub uc: u64,
}

/// 在栈顶 `sp` 下面建信号帧（`sp` 已经是要用的栈：用户栈减去红区，或者备用信号栈的顶）。
#[allow(clippy::too_many_arguments)]
pub fn build(
    sp: u64,
    regs: &Regs,
    fx: &[u8; 512],
    restorer: u64,
    oldmask: u64,
    info: &Info,
    altstack: (u64, u64, u32),
    err: u64,
    trapno: u64,
    cr2: u64,
) -> Built {
    let fp = (sp - FPSTATE as u64) & !63;
    // 进处理函数时 (rsp + 8) 16 字节对齐，和刚 call 进来一样
    let frame = ((fp - FRAME as u64) & !15) - 8;
    let len = (fp + FPSTATE as u64 - frame) as usize;
    let mut b = alloc::vec![0u8; len];
    let put =
        |b: &mut Vec<u8>, off: usize, v: u64| b[off..off + 8].copy_from_slice(&v.to_le_bytes());
    put(&mut b, 0, restorer);
    // uc_flags、uc_link 是 0；uc_stack
    put(&mut b, UC_STACK, altstack.0);
    b[UC_STACK + 8..UC_STACK + 12].copy_from_slice(&altstack.2.to_le_bytes());
    put(&mut b, UC_STACK + 16, altstack.1);
    for (i, w) in regs.words().iter().enumerate() {
        put(&mut b, UC_MCONTEXT + i * 8, *w);
    }
    // cs = 0x33（用户代码段），ss = 0x2b：只是给读的人看，回来时不用
    b[MC_SEG..MC_SEG + 2].copy_from_slice(&0x33u16.to_le_bytes());
    b[MC_SEG + 6..MC_SEG + 8].copy_from_slice(&0x2bu16.to_le_bytes());
    put(&mut b, MC_ERR, err);
    put(&mut b, MC_ERR + 8, trapno);
    put(&mut b, MC_OLDMASK, oldmask);
    put(&mut b, MC_CR2, cr2);
    put(&mut b, MC_FPSTATE, fp);
    put(&mut b, UC_SIGMASK, oldmask);
    b[INFO..INFO + 128].copy_from_slice(&info.to_bytes());
    let o = (fp - frame) as usize;
    b[o..o + FPSTATE].copy_from_slice(fx);
    Built {
        frame,
        bytes: b,
        info: frame + INFO as u64,
        uc: frame + UC as u64,
    }
}

/// `rt_sigreturn`：`uc` 是 ucontext 的地址（处理函数 `ret` 掉 pretcode 以后的 rsp）。
/// 给出 ucontext（含 sigcontext）的字节，返回寄存器、恢复的信号屏蔽字和 fpstate 的地址。
pub fn parse_uc(b: &[u8]) -> Option<(Regs, u64, u64)> {
    let base = UC;
    if b.len() < UC_SIGMASK + 8 - base {
        return None;
    }
    let q = |off: usize| u64::from_le_bytes(b[off - base..off - base + 8].try_into().unwrap());
    let w: Vec<u64> = (0..18).map(|i| q(UC_MCONTEXT + i * 8)).collect();
    Some((Regs::from_words(&w), q(UC_SIGMASK), q(MC_FPSTATE)))
}

/// ucontext 从开头到 uc_sigmask 末尾的长度（`rt_sigreturn` 读这么多）
pub const UC_LEN: usize = UC_SIGMASK + 8 - UC;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_linux() {
        // Linux x86_64：sizeof(struct ucontext) = 304（含 8 字节的 sigset），siginfo 在 pretcode 之后 312 字节
        assert_eq!(INFO - UC, 304);
        assert_eq!(UC_MCONTEXT - UC, 40);
        assert_eq!(MC_FPSTATE - UC_MCONTEXT, 184);
        assert_eq!(FRAME, 8 + 304 + 128);
    }

    #[test]
    fn build_and_return() {
        let regs = Regs {
            rax: 1,
            rbx: 2,
            rsp: 0x7fff_0000,
            rip: 0x401000,
            rflags: 0x246,
            r15: 15,
            ..Regs::default()
        };
        let mut fx = [0u8; 512];
        fx[24] = 0x80;
        let info = Info {
            signo: SIGUSR1,
            code: SI_USER,
            pid: 7,
            ..Info::default()
        };
        let b = build(
            0x7fff_0000 - 128,
            &regs,
            &fx,
            0x40_2000,
            0x5,
            &info,
            (0, 0, SS_DISABLE),
            0,
            0,
            0,
        );
        assert_eq!((b.frame + 8) % 16, 0);
        assert_eq!(b.uc, b.frame + 8);
        assert_eq!(&b.bytes[0..8], &0x40_2000u64.to_le_bytes());
        let fp = u64::from_le_bytes(b.bytes[MC_FPSTATE..MC_FPSTATE + 8].try_into().unwrap());
        assert_eq!(fp % 64, 0);
        assert_eq!(b.bytes[(fp - b.frame) as usize + 24], 0x80);
        // siginfo：signo、pid
        let i = (b.info - b.frame) as usize;
        assert_eq!(b.bytes[i], SIGUSR1 as u8);
        assert_eq!(b.bytes[i + 16], 7);
        // 处理函数返回后 rsp = frame + 8 = &uc；rt_sigreturn 从那里读回来
        let uc = &b.bytes[8..8 + UC_LEN];
        let (r, mask, fpp) = parse_uc(uc).unwrap();
        assert_eq!(r, regs);
        assert_eq!(mask, 0x5);
        assert_eq!(fpp, fp);
    }

    #[test]
    fn defaults() {
        assert_eq!(
            disposition(SIGCHLD, &Action::default()),
            Disposition::Ignore
        );
        assert_eq!(
            disposition(SIGTERM, &Action::default()),
            Disposition::Terminate
        );
        let ign = Action {
            handler: SIG_IGN,
            ..Action::default()
        };
        assert_eq!(disposition(SIGTERM, &ign), Disposition::Ignore);
        assert_eq!(disposition(SIGKILL, &ign), Disposition::Terminate);
        assert_eq!(disposition(SIGSTOP, &ign), Disposition::Stop);
        assert_eq!(disposition(SIGTSTP, &Action::default()), Disposition::Stop);
        assert_eq!(disposition(SIGTSTP, &ign), Disposition::Ignore);
        assert_eq!(
            disposition(SIGCONT, &Action::default()),
            Disposition::Ignore
        );
        assert_eq!(stop_status(SIGTSTP), 0x147f);
        assert_eq!(first(bit(SIGTERM) | bit(SIGUSR1)), Some(SIGUSR1));
        assert_eq!(exit_status(3), 0x300);
        let a = Action {
            handler: 0x1234,
            flags: SA_RESTORER | SA_RESTART,
            restorer: 0x5678,
            mask: bit(SIGINT),
        };
        assert_eq!(Action::from_bytes(&a.to_bytes()), a);
    }
}
