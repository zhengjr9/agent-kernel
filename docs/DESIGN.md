# agent-kernel 设计文档

## 1. 目标

做一个 **AI Native 的 Agent 内核**：

1. 用 Rust 从零写的轻量 x86_64 内核，能在 QEMU/KVM 等 hypervisor 里直接启动，并为嵌套虚拟化（自己当 L1 hypervisor）做准备。
2. **内核本身就是集群节点**：kubelet 的职责（注册、心跳、接收并运行工作负载、上报结果）直接内置在内核里，开机即入集群，不需要再装一层 OS + 容器运行时 + kubelet。
3. **内核为 AI Agent 提供 Hook**：AI Agent 可以把自己的逻辑挂到内核的关键路径上（任务启动、工具调用、任务结束、心跳、开机），在内核里同步执行，可以观察，也可以拦截。
4. 控制面（API、调度器、节点网关）同样用 Rust 重写，精简到能读懂、能改。

这是第一个可运行的最小版本（v0.1），目标是把整条链路打通、把边界和接口定下来，而不是一次性替代 Linux + Kubernetes。

## 2. 总体架构

```
                    ┌──────────────────────────── akd（控制面，宿主进程）───────────────────────────┐
  akctl / 外部       │  HTTP API ──► 集群状态（节点/任务/Hook/事件） ◄── 调度器（过滤 + 打分 + 重排） │
  AI Agent  ──HTTP──►│      ▲                       ▲                                                 │
  (订阅 /events)     │      │                       │                      ask 工具后端（AK_LLM_CMD） │
                    │      └──────── 节点网关（TCP，一行一条消息）◄──────────────────┘                │
                    └──────────────────────────────▲─────────────────────────────────────────────────┘
                                                   │ QEMU 把 COM2 接成 TCP 连接
            ┌──────────────────────────────────────┴───────────────────────────┐
            │ ak-kernel（每个 VM 一个实例）                                     │
            │  PVH 启动 → 长模式 → 异常表 → 堆 → VMX 探测/开启                  │
            │  ┌────────────── ak-agent：内置节点 agent ───────────────────┐   │
            │  │ 注册/心跳/收任务 ── AgentScript VM（沙箱）── 工具（kv/ask/…）│   │
            │  │            ▲ Hook 总线：boot / task.start / tool.call /     │   │
            │  │            │           task.exit / heartbeat               │   │
            │  └────────────┴──────────────────────────────────────────────┘   │
            └──────────────────────────────────────────────────────────────────┘
```

### Crate 划分

| crate | 环境 | 作用 |
|-------|------|------|
| `kernel/`（ak-kernel） | `no_std`，`x86_64-unknown-none` | 启动、物理内存和四级页表、中断（APIC / IOAPIC / MSI-X）、多核、抢占式调度器、ring 3 进程和系统调用、ELF 装载、VFS + akfs v2、串口、异常和崩溃转储、堆、时钟、virtio-net + TCP/IP（smoltcp）、virtio-blk / rng / vsock、ACPI（MADT、关机和重启）、VMX/SVM，把平台能力交给 ak-agent |
| `kernel/user/`（ak-user） | `no_std`，`x86_64-unknown-none`，静态 PIE | 用户态运行库（系统调用封装、`_start`、只增不减的堆）和测试程序 `hello` / `evil` / `systest` / `fsutil`；`kernel/build.rs` 把前三个编进内核做启动自检 |
| `crates/ak-agent` | `no_std` + alloc | 节点 agent 状态机 + Hook 总线；通过 `Link`/`Platform` trait 与平台解耦，`Runtime` trait（线程、大锁、事件计数）让节点同时跑多个任务（`concurrent.rs`），`ProcessRuntime` trait 跑用户态程序 |
| `crates/ak-vm` | `no_std` + alloc | AgentScript 编译器和沙箱解释器 |
| `crates/ak-linux` | `no_std` + alloc | OCI 镜像：根文件系统归档（`AKROOT01`）、内存文件系统、Linux 系统调用的文件部分（路径解析、文件描述符、管道、卷）、VMA 记账、SHA-256；内核和 akd 共用 |
| `crates/ak-proto` | `no_std` + alloc | 节点 ↔ 控制面的行协议；akfs v2 文件系统（内核、单元测试和宿主机工具 `akfs` 共用） |
| `crates/ak-controller` | std，**无第三方依赖** | `akd`（k8s 风格 API + 控制器 + 调度器 + 网关）和 `akctl` |
| `crates/ak-node-sim` | std | 在宿主进程里跑同一份 ak-agent，用于测试和本地开发 |
| `crates/ak-kv` | std，**无第三方依赖** | `akv`：etcd 风格的复制键值存储（Raft + MVCC + WAL，接口兼容 etcd v3 的 JSON 网关）和 `akv-bench` |

关键决定：**节点 agent 和 VM 都是 `no_std` 库**，内核和模拟节点共用同一份代码。所以绝大部分逻辑可以在宿主上用 `cargo test` 测，内核只负责很薄的一层平台适配。

## 3. 内核

### 启动

- 使用 **PVH 启动协议**：ELF 里带 `XEN_ELFNOTE_PHYS32_ENTRY` 注记，QEMU（`-kernel`）、Firecracker、cloud-hypervisor 都能直接加载，不需要 bootloader 和 GRUB。
- 入口在 32 位保护模式：建立恒等映射前 1 GiB 的临时页表（2 MiB 大页）→ 开 PAE → `EFER.LME` → 开分页 → 装 64 位 GDT → `retf` 进入 64 位 → `kmain(start_info)`。
- 内核链接在物理地址 1 MiB，虚拟地址 = 物理地址。进 Rust 以后依次：带 TSS 和用户态段的 GDT（`gdt.rs`）→ IDT → 静态堆 → 时钟 → 解析 PVH 内存表 → 帧分配器（`mm.rs`）→ 内核自己的四级页表（`paging.rs`）→ 打开堆扩展 → SYSCALL MSR → 随机数种子 → ACPI（MADT）→ 本地 APIC / IOAPIC / APIC 定时器（`irq=poll` 时只开用户程序的 LAPIC 时间片计时器）→ 调度器 → VMX/SVM 探测 → 启动其余 CPU → 打开时钟中断 → 设备 → 内置节点 agent（`ak_agent::serve`）。

### 子系统（v0.1）

| 模块 | 说明 |
|------|------|
| `serial` | 16550 串口驱动。COM1 是控制台，COM2 是到控制面的数据链路（没有网卡或没给 `cp=` 时） |
| `idt` | 256 个向量的汇编桩：0–31 是异常（内核态的交给 `crash`：寄存器、缺页原因、回溯、崩溃记录，然后停机），32–255 是外部中断和 IPI（保存全部通用寄存器后按向量分发，记每个向量的次数，中断返回前按需换线程）；从用户态来的先 `swapgs`，中断照常分发，然后现场交给进程运行时；双重错误 / NMI 用 IST1，缺页用 IST2 |
| `gdt` | 每个 CPU 一份 GDT（内核段、SYSRET 要求排列的用户段、64 位 TSS）和 TSS：RSP0 是用户态陷入用的中转栈，IST1 / IST2 是双重错误和缺页的栈；VMX 的宿主 TR 也用它 |
| `acpi` | ACPI 表：RSDP（PVH 启动信息给的地址，没有就按规范扫 EBDA 和 0xE0000–0xFFFFF）→ RSDT/XSDT → 按签名找表并校验；解析 MADT（CPU 的 APIC ID、IOAPIC、ISA 中断重定向、x2APIC 条目）和 FADT + DSDT 的 `_S5_`（关机和重启） |
| `apic` | 本地 APIC（有 x2APIC 就用 MSR，否则 MMIO 的 xAPIC）、IOAPIC 重定向表、把 8259 重映射到 0xE0 再全部屏蔽；APIC 定时器按 TSC 校准（周期模式驱动调度，单次模式开机自检一次）；INIT / STARTUP / 固定向量的 IPI；MSI 消息格式 |
| `mm` | 物理页帧分配器：PVH 内存表里所有可用内存，一位一页的位图，从高地址往低分配（L2 沙箱的固定窗口留在低处），统计总量和空闲量；锁关中断（堆在自己的锁里扩展时会来要页） |
| `paging` | 内核的四级页表（全部内存恒等映射、W^X、保护页、MMIO 不缓存，4 GiB 以上的设备寄存器用 `map_mmio` 补）和每个进程的用户地址空间；每个 CPU 上线时设 NX / WP / PGE / SMEP / OSFXSR |
| `heap` | 有序空闲链表分配器：先用内核映像里 32 MiB 的静态区域，不够时向帧分配器要物理连续的页扩展（L2 guest 里只用静态区域）；锁关中断 |
| `sync` | 关中断的票据自旋锁、`irq_save` / `irq_restore` |
| `sched` | 抢占式调度器：内核线程、每个 CPU 一个分级运行队列、时间片、优先级、老化、优先级继承、睡眠 / 唤醒、事件计数、睡眠锁、空闲 `hlt`（见下面“中断、多核和调度”）；每 CPU 数据里有用户态进程进出内核用的字段 |
| `smp` | 实模式跳板 + INIT-SIPI-SIPI 启动其余 CPU，每个 AP 用内核页表、装自己的 GDT / TSS |
| `irq` | 设备中断：virtio 的 MSI-X、串口经 IOAPIC；`[irq]` 统计行 |
| `rt` | 节点 agent 的并发运行时（`ak_agent::Runtime`）：任务线程、大锁、事件计数 |
| `process` / `syscall` / `elf` | ring 3 进程（每个进程一个 CR3）、“跑到陷入为止”的进入/返回、19 个系统调用、ELF64 静态程序和静态 PIE 装载；实现 ak-agent 的 `ProcessRuntime`：进程跑在 Pod 的任务线程里，用户代码在大锁外执行，被时钟中断抢占 |
| `utimer` | `irq=poll`（没有周期时钟中断）时用户程序的时间片：LAPIC 一次性计时器（向量 0xF0） |
| `vfs` | 挂载表（`/` 是磁盘上的 akfs v2，`/run` 是内存里的 akfs v2），按调用者的 uid/gid 检查权限；agent 的文件工具和用户进程的文件系统调用都走它 |
| `crash` | panic 和内核态异常：寄存器、缺页原因、帧指针回溯，写进磁盘的崩溃记录块 |
| `rng` / `virtio_rng` | ChaCha20 随机数生成器，种子来自 virtio-rng、RDSEED/RDRAND、TSC 抖动 |
| `virtio_pci` / `virtio_vsock` | virtio 1.x modern PCI 传输层 + split virtqueue；vsock 控制面链路 |
| `schedtest` | `selftest=1` 时的调度器和中断自检（`schedtest=0` 跳过） |
| `selftest` | `selftest=1` 的内存 / 页表 / 用户态 / 隔离自检（还有每个 CPU 上同时跑用户进程），`fstest=` 文件系统断电测试，`crashtest=` 故意崩溃 |
| `rtc` | 开机时读一次 CMOS 实时时钟的日期和时间（墙上时间：`time` 工具、文件的 mtime、崩溃记录的时间戳） |
| `clock` | 用 PIT 通道 2 校准 TSC，得到毫秒时钟（TCP 定时器、调度器、`ms` 工具用）和墙上时间 |
| `pci` | PCI 配置空间（0xCF8/0xCFC）枚举、BAR、打开总线主控 |
| `virtio_net` | virtio-net 网卡驱动：legacy I/O 接口、split virtqueue（收发各一条，最多 256 项），收到帧时来 MSI-X 中断（没有就轮询），缓冲区是恒等映射的静态内存，直接给设备 DMA |
| `net` | smoltcp（`no_std`，IPv4 + DHCP + TCP）：开机用 DHCP 拿地址；`cp=IP:端口` 时控制面链路走 TCP（断了自动重连）；Agent 的 `http` 工具在这里发 HTTP/1.1 请求 |
| `pvh` | 解析 `hvm_start_info`：命令行（`node=名字`）、完整的内存表（地址、大小、类型）和 ACPI RSDP 地址 |
| `vmx` | Intel：检测 VMX、配置 `IA32_FEATURE_CONTROL`、按 fixed MSR 调整 CR0/CR4、`VMXON`；建 VMCS 和四级 EPT，用 `VMLAUNCH`/`VMRESUME` 跑 L2 guest |
| `l2` | 两条路径共用的 L2 guest：内存、代码、guest 页表和自检判定 |
| `svm` | AMD：检测 AMD-V、开 `EFER.SVME`、设主机保存区、建 VMCB 和嵌套页表，用 `VMRUN` 跑 L2 guest 并处理 `#VMEXIT` |

### 中断、多核和调度

**中断**：开机先把 8259 重映射到 0xE0 并全部屏蔽（固件留下的映射里 PIT 的 IRQ 0 落在向量 8 上，就是“双重错误”），再从 ACPI MADT 找到 LAPIC 和 IOAPIC：有 x2APIC 就用（命令行 `apic=xapic` 不用），LAPIC 和 IOAPIC 的寄存器在 4 GiB 以下的高处，内核页表把 4 GiB 以下不是内存的地方都恒等映射成不缓存（`paging.rs`，4 GiB 以上的 MSI-X 表这类用 `paging::map_mmio` 补）。向量的分配（`apic.rs` 开头的表）：0x20 是每个 CPU 自己的 APIC 定时器，0x21 是调度 IPI，0x30–0x3F 是经 IOAPIC 的 ISA 中断（COM2 是 IRQ 3），0x50 起是 MSI / MSI-X，0xE0–0xEF 是重映射过的 8259（屏蔽），0xF0 是 `irq=poll` 时用户程序的时间片计时器（`utimer.rs`），0xFF 是 APIC 的伪中断（不发 EOI）。APIC 定时器用已经按 PIT 校准过的 TSC 量频率（分频 16），开机时用单次模式自检一次，之后每个 CPU 周期模式 100 Hz。virtio-net（两块网卡）收到帧时、virtio-blk 请求完成时经 MSI-X 来中断（所有 virtio 设备共用一个向量），COM2 的链路收到数据时经 IOAPIC 来中断；中断处理函数只推进节点 agent 的事件计数（`rt::EVENT`）、叫醒等着的线程，真正的收包、TCP 都在拿着大锁的线程里做。每个向量收到多少次中断、每个 CPU 的时钟中断数和忙的时钟中断数、调度 IPI、切换和抢占次数都在控制台的 `[irq]` 行里（`stats=秒` 控制多久打一次，默认 20 秒），`[sched]` 行是占 CPU 最多的几个线程。`irq=poll` 时什么中断都不开，退回轮询：调度器变成协作式（只在等待、让出时换线程），没有时钟中断时空闲循环自己转着看到点的睡眠线程。

**多核**：MADT 里列出的其余 CPU 用 INIT-SIPI-SIPI 启动（`smp.rs`，`cpus=N` 最多用 N 个）：实模式跳板复制到物理地址 0x8000，依次进保护模式、开 PAE 用内核自己的页表（`paging.rs` 的 PML4 在内核映像里、4 GiB 以下；跳板那一页是可执行的）、开长模式（EFER.LME、NXE）和分页、装这个 CPU 自己的 GDT（每个 CPU 一份 GDT 和 TSS，TSS 描述符有忙位、不能共用；中转栈和 IST 栈由启动处理器事先从堆上分好）、换到给这个 CPU 分的 64 KiB 栈，进 `ak_ap_main`：重新装段寄存器和 TR、GS 基址指向自己的每 CPU 数据（`sched::PerCpu`，`gs:[0]` 是自己的地址）、装 IDT、设 CR0.WP 和 CR4 的 PGE / SMEP / OSFXSR、写 SYSCALL 的 MSR（每个 CPU 一份）、打开自己的 LAPIC，然后进空闲循环，收到第一个调度 IPI 后开自己的定时器。节点在 HELLO 里报真实的 `cpus=`。

**锁**：中断处理函数、调度器、堆、控制台用关中断的票据自旋锁（`sync.rs`：先来先得；持锁时关着本 CPU 的中断，所以不会在持锁时被抢占，也不能睡眠；嵌套顺序是调度器 → 堆 → 帧分配器 → 控制台）。节点 agent 的全部状态（kv、Hook、信箱、服务型 Pod）、网络栈（smoltcp 和两块网卡）、akfs 磁盘由一把**大锁**（`rt::AGENT`，调度器的睡眠锁）保护：拿不到就睡，持锁时可以被抢占、可以睡眠；等锁的线程优先级更高时，持锁的线程临时继承它的优先级。AgentScript 程序在大锁外执行，所以几个任务的计算真正并行，共享状态的访问（工具调用、tick）串行。这把锁是有意的粗粒度：网络栈和 agent 的状态机都不是为并发写的，大锁让它们保持单线程的语义。

**调度器**（`sched.rs`，文件开头的注释写着用户态进程怎么跑在线程里）：
- 调度单位是内核线程：每个线程一块 256 KiB 的内核栈，切换时只存被调用者保存的寄存器和 RFLAGS（内核目标是软浮点，没有 FPU / SSE 状态；用户进程的 x87/SSE 状态由进程自己在进出用户态时存取）；`spawn(名字, 优先级, 绑定的 CPU, 闭包)`、`yield_now`、`wait_until(键, 条件, 超时)` / `wake(键)`（条件在调度器锁里检查，不会丢唤醒）、`sleep_ms`、`Event`（事件计数）、`Mutex`（睡眠锁）、`exit`（栈在切走之后由下一个线程释放）。
- 优先级 0–3，0 最高，留给内核自己的线程（启动线程就是节点 agent 的分发线程）；Pod 的任务线程是 1–3，来自 RUN 的 `prio=`：控制面按 PriorityClass 的值和 QoS 算（值 ≥ 1000 或 Guaranteed 是 1，值小于 0 或者值是 0 而 QoS 是 BestEffort 是 3，其余是 2；见 `scheduler.rs` 的 `cpu_priority`）。挑线程时严格按优先级、同一级轮转；排队每等 100 ms 有效优先级升一级（最多到 1），低优先级的不会饿死。
- 每个 CPU 一个分级的运行队列，整个调度器一把锁（CPU 不多，一把锁简单可靠）；线程变成就绪时放到绑定的 CPU、上次跑的 CPU（空闲的话）、任意空闲的 CPU 或者排队最短的 CPU，再给那个 CPU 发调度 IPI；CPU 自己的队列空了就从排队最长的 CPU 偷一个没绑定的线程。
- 时间片 20 ms（两个时钟中断）：用完、而且同一级（或老化到同一级以上）有人在等就换；更高优先级的线程就绪时马上抢占。换线程发生在中断返回前，被打断的线程的现场留在它自己的栈上。
- 空闲时 `sti; hlt`，等下一个中断。

**节点同时跑多个 Pod**：内核的启动线程调 `ak_agent::serve`（见 `crates/ak-agent/src/concurrent.rs`）变成分发线程，每个 RUN 起一个任务线程（名字 `task-<id>`）。任务槽默认每个 CPU 一个，命令行 `slots=N` 可以改（CPU 密集的任务比 CPU 多时按时间片轮流跑）；HELLO 报 `slots=`，`busy=` 是逗号分开的所有正在跑和排队的任务；控制面按槽数调度（Node 的 `status.capacity.pods` 就是槽数），满了的节点 `Busy`。等控制面回答（`ask`、`call`、`api`、`stdin@`……）、等网络、`sleep` 的任务放开大锁睡到下一个事件，不占 CPU；分发线程（优先级 0）在任务跑着时照样处理心跳、Hook、CANCEL、服务型 Pod 的请求，所以 CPU 密集的 Pod 挡不住服务型 Pod。链路上收到的消息由拿着大锁的线程分拣：发给某个任务的（`ANSWER` / `CANCEL` / `STOP` / `CONT` / `STREAM`）进它的信箱，其余的给分发线程；控制面重启后的 `RESYNC` 由分发线程回一个报告所有任务的 HELLO，再转给每个在等回答的任务让它重发请求。模拟节点用同一套代码，任务线程是宿主线程（`--slots N`，默认 1）。

**测量**（开发机，4 vCPU，QEMU 8.2 TCG，`scripts/smp-test.sh`）：两个 CPU 密集的 Pod（各 300 万次循环、900 万条指令）在 2 个 CPU 的节点上同时跑，两个都只比单独跑时多用了几十毫秒，吞吐是单独跑一个的 1.8–2.0 倍（宿主机空闲的 CPU 不够时会低一些）；1 个 CPU 的节点上一个死循环的 Pod 跑着时，服务型 Pod 经 `services/proxy` 十几毫秒回答，第二个 Pod 200 毫秒左右跑完；优先级 1 的 Pod 比先开始的优先级 3 的 Pod 先跑完；内核自检里两个绑在同一个 CPU 上、不让出的忙循环都有进展，优先级 1 的拿到的 CPU 大约是优先级 3 的十几倍；同一个 CPU 上有不让出的优先级 3 的忙循环时，优先级 1 的线程睡 5 毫秒平均晚 5 毫秒、最多晚 6 毫秒醒来（就是下一个 10 毫秒的时钟中断，忙循环不额外拖延）；等事件的线程在通知后 0–1 毫秒醒来；2 个 CPU 上两个忙循环的总计算量是一个的 2.0 倍左右，4 个 CPU 时受宿主机空闲 CPU 的限制在 1–2.3 倍之间。空闲的内核节点（注册好、没有 Pod）以前一直轮询，占满宿主机的一个 CPU；现在 `hlt` 等中断，只占 1.7% 左右（QEMU TCG 进程 10 秒里的 CPU 时间），所以同一台机器上的几个 QEMU 节点不再互相抢 CPU，`scripts/smoke.sh` 在空闲的开发机上不到一分钟跑完。

**用户态进程和调度器**：用户态程序的 Pod 和 AgentScript 的一样有自己的任务线程。线程关中断、装上进程的 CR3 和 x87/SSE 状态、把自己的栈指针和进程现场的地址记进每 CPU 数据、`swapgs`、`iretq` 进用户态；系统调用（SYSCALL 进来先 `swapgs`）、CPU 异常和**任何中断**（中断桩看到 CS 的 RPL 是 3 就先 `swapgs`，照常分发、发 EOI）都在这个 CPU 的 TSS.RSP0 中转栈上把寄存器存进进程，然后直接切回那个线程的栈，从“进用户态”的调用返回。所以同一个 100 Hz 的时钟中断既抢占内核线程，也把死循环的用户程序打断：线程回到内核后在 `sched::preempt_point` 让出 CPU，之后可能在别的 CPU 上再进用户态（每 CPU 数据里的字段都是进用户态时现写的，RSP0 不用随线程改）。用户代码在节点 agent 的大锁外跑（`ProcSpec::rt`），系统调用拿着大锁处理（VFS、工具调用、标准输入）；`sleep` 和 `yield` 放开大锁真正睡、真正让出。内核自检在每个 CPU 上各起一个绑定的线程同时跑用户程序（正常退出、被时钟中断打断直到 CPU 时间用完、写内核内存被杀），检查每 CPU 的 GDT/TSS、SYSCALL 的 MSR 和 `swapgs`。

**尚未完成**：堆上分的线程栈没有保护页（栈溢出就是内存踩坏；启动处理器的引导栈和 IST 栈有保护页）；大锁让同一个节点上的任务访问共享状态时串行（工具调用、网络、kv 的吞吐是单线程的），服务型 Pod 的请求都在分发线程上一个一个地跑（不按 Pod 并发）；调度器一把全局锁、没有 NUMA 和缓存亲和的考虑，负载均衡只有空闲时偷和就绪时挑空闲 CPU；设备中断都发给启动处理器，没有中断亲和；时钟是固定的 100 Hz（没有无时钟空闲）；磁盘请求同步地等完成（等的时候放开 CPU，但拿着大锁）；x2APIC 在 QEMU TCG 上没有（TCG 的 `-cpu max` 不报 x2APIC，那里用 xAPIC），x2APIC 的路径只在真机 / KVM 上跑；没有 CPU 热插拔和关机时停掉其余 CPU；模拟节点的优先级不起作用（交给宿主操作系统调度）；CPU 的配额只有燃料（指令数），没有按时间片的 CPU 份额（`requests.cpu` 不影响节点上的调度）。

### 网络

`scripts/run-node.sh` 加 `AK_NET=1` 时，QEMU 给内核一块 `virtio-net-pci`（`disable-modern=on`，走 legacy 接口）接在 user 网络上，内核命令行带 `cp=10.0.2.2:端口`（控制面在宿主机回环地址上时换成 10.0.2.2，是主机名时先解析成 IP）。启动时：

1. 扫 PCI 找到网卡（vendor 0x1af4、device 0x1000），初始化收发队列，读出 MAC；
2. smoltcp 用 DHCP 拿地址（QEMU user 网络给 10.0.2.15/24，网关 10.0.2.2），最多等 30 秒；
3. 节点 agent 用 TCP 连控制面网关，HELLO 里带 `ip=`；连接断了每秒重连一次，控制面在新连接上发 `RESYNC`，节点重新注册（和串口链路一样）；
4. 有 IP 的节点才在 HELLO 的 `caps` 里宣称 `http`，所以 `caps: [http]` 的 Pod 只会调度到有网卡的节点上。

Agent 的 `http` 工具：`"GET" "http://10.0.2.2:8000/x" "" http`（方法、URL、请求体），返回响应体；非 2xx 时任务以 `HTTP 404: …` 失败。响应最多 96 KiB，15 秒超时。在 L2 沙箱里跑的任务调 `http` 也会经 hypercall 回到 L1 由这里发出。

Agent 的 `udp` 工具（需要 `caps: [udp]`）：`"dns:53" "query" udp`，发一个数据报（最多 1400 字节），返回 3 秒内从对方回来的第一个数据报，没有回答时报错；路由和 `tcp` 一样（ClusterIP 由控制面选端点，Pod IP 带 `AK-SOURCE`）。

Agent 的 `tcp` 工具（需要 `caps: [tcp]`）：`"redis:6379" "PING" tcp`（`主机:端口`、要发的字节），连上、发出字节、关掉写方向，读到对方关闭为止，返回读到的全部字节（最多 96 KiB，15 秒超时）。主机名解析和路由和 `http` 一样：ClusterIP 由控制面选端点（同一个 Pod 网络上就直连），本节点的 Pod 就地跑，别的 Pod 网络经控制面转发，其余地址节点自己连。连 Pod IP 时先发一行 `AK-SOURCE 命名空间/Pod 名`（和 HTTP 的 `X-AK-Source` 一样，接收方按它执行 NetworkPolicy），连集群外的地址时原样发。

- **域名**：内核用 UDP（smoltcp）查 DNS，报文编解码在 `ak-proto::dns`（内核、模拟节点和控制面共用）。控制面开了集群 DNS（`akd --dns`）时，WELCOME 带 `dns=端口`，节点向控制面所在的地址查询；没有集群 DNS 时查 DHCP 给的 DNS 服务器（QEMU user 网络是 10.0.2.3）。短名按 k8s 的 search 规则补全：`web` → `web.<ns>.svc.cluster.local`（`<ns>` 是 Pod 的命名空间，节点从 `POD_NAMESPACE` 拿到），`web.other` 先试 `web.other.svc.cluster.local` 再按原样，三段以上的名字按原样。只查 A 记录，没有缓存。
- **Service**：解析出来的地址落在 Service 段（10.96.0.0/16）时，请求经链路交给控制面（`HTTP mode=service`），由控制面转给 Service 的后端（见 6 节“集群网络”）。
- **HTTPS**：内核里没有 TLS。`https://` 的请求经链路交给控制面代发（`HTTP mode=egress`）：rustls 做 TLS，证书按 Mozilla 根证书（webpki-roots）校验，`akd --egress-ca` 可以再加信任的 CA。所以 TLS 终止在控制面，控制面能看到请求内容。
- **Pod 网络**：内核节点可以再接一块 virtio-net 网卡（MAC 前缀 `52:54:00:a4`，`podnet.rs`），QEMU 用 `-netdev dgram` 把以太网帧经 UDP 发给 `akd --pod-net` 的二层交换机（按源 MAC 学习、广播和未知地址泛洪，相当于 CNI 的网桥）。所有内核节点在同一个 10.244.0.0/16 网段里，每个节点一个 /24：节点自己是 `.1`（WELCOME 的 `podip=`），节点上的每个服务型 Pod 从 `.2` 起分一个自己的地址（RUN 的 `podip=`，控制面分配）。网卡上开着 smoltcp 的 AnyIP，路由把本节点的 /24 交给这块网卡，所以一块网卡能接很多个地址；ARP 请求只回本节点在用的地址（节点地址和正在服务的 Pod 地址），别的都不理，节点每 10 秒给每个地址发一次免费 ARP 让交换机记住它们。`http` 发往 10.244.x.y 的请求走这块网卡，直接连到对端节点；服务型 Pod 在这块网卡上按自己的 IP 和端口监听，所以同一节点上的几个 Pod 可以用同一个端口。`scripts/run-node.sh` 设 `AK_PODNET=127.0.0.1:47100` 就加这块网卡（MAC 和本地 UDP 端口按节点名算）。只有 Pod 网卡、链路走串口的节点查域名时经控制面解析（`RESOLVE`）。
- **跨宿主机的 Pod 网络**（`overlay.rs`，覆盖网络）：每台宿主机上跑一个交换机，这台机器上的内核节点接它：有控制面的机器是 `akd --pod-net`，别的机器是单独的 `ak-podnet --listen`（节点镜像里带着）。交换机之间经 **覆盖端口** 互相转发（`akd --pod-net-overlay 0.0.0.0:4789 --pod-net-peer 10.0.0.2:4789,…`，`ak-podnet --overlay … --peer …`），帧外面套一层 VXLAN 头（RFC 7348，8 字节，24 位 VNI，`--pod-net-vni` / `--vni`，默认 1，和 Linux 的 VXLAN、flannel 的 vxlan 后端一样是“UDP 里装以太网帧”）。从本地端口进来的帧按源 MAC 学成“本机的这个节点”，从覆盖端口进来的学成“对面那台宿主机”；单播只发给学到的位置，广播 / 组播 / 没学到的地址（ARP 请求）发给所有本地节点和所有对等宿主机，从对等宿主机来的这种帧只发给本地节点（全互联、水平分割，不绕圈）；只收配置过的对等宿主机的包，VNI 不对、不是 VXLAN 的丢掉，学到的地址 5 分钟不出现就忘掉；第一次学到一个地址时交换机打一行日志（`learned … via peer …`）。每个节点的 /24 由控制面按节点编号分配，全集群唯一，所以一个 10.244.0.0/16 二层网段跨过了宿主机，ARP、直连、服务型 Pod、Endpoints 的直连路由都照常工作。交换机在别的机器上时 `run-node.sh` 用 `AK_PODNET=交换机:端口 AK_PODNET_LOCAL=本机地址`。
- **覆盖网络的加密和认证**（`overlay_crypto.rs`）：给所有宿主机的交换机同一个预共享的集群密钥（`akd --pod-net-key FILE`、`ak-podnet --key FILE`，或者环境变量 `AK_PODNET_KEY_FILE=FILE`、`AK_PODNET_KEY=内容`），宿主机之间的每个包都用 AEAD 封起来；**没配密钥时覆盖网络是明文**（和以前一样，交换机启动时打一行 `PLAINTEXT` 提醒），只按对等宿主机的地址过滤。
  - 密钥文件一行一个密钥（去掉两头空白、空行和 `#` 开头的行；至少 32 字节，用 `openssl rand -base64 32` 生成，HKDF 不是口令哈希，别用好记的口令），最多两行：**第一行用来发，两行都用来收**。真正的 256 位 AEAD 密钥和 4 字节的密钥编号用 HKDF-SHA256 从这一行派生（固定的 salt，不同的 info），密钥编号写在包头里，接收方按它挑密钥，日志里也只打编号。
  - 线上格式（UDP 载荷）：`0xA1`（类型）、3 字节保留（0）、4 字节密钥编号、12 字节 nonce（8 字节发送方纪元 + 4 字节计数器）、密文（里面是原来的 8 字节 VXLAN 头加以太网帧）、16 字节 Poly1305 标签；前 20 字节作附加数据一起认证。算法是 ChaCha20-Poly1305（ring；纯软件也快、常数时间）。类型字节没有 VXLAN 的 I 位，所以没配密钥的交换机把加密包当作“不是 VXLAN”丢掉（日志说它收到了读不了的加密包），配了密钥的交换机不收明文 VXLAN 包。
  - nonce 不重复：发送方纪元是交换机启动时的 Unix 秒数加 32 位随机数，计数器每个包加一、所有对等宿主机共用，用完 2^32 个包时换一个纪元（秒数至少加一）。同一把密钥下只有两台交换机在同一秒启动、32 位随机数也一样时 nonce 才会重复。
  - 重放：接收方先认证，认证过的包才动重放状态。每台对等宿主机记“当前纪元”和“上一个纪元”，各有一个 2048 包的滑动窗口（容得下乱序，见过的、比窗口还旧的丢掉）；秒数不小于当前纪元的新纪元表示对方重启了或计数器用完了，切过去，原来的当前纪元变成上一个；比当前纪元早的纪元当作录下来的旧流量丢掉。
  - 计数：交换机有变化时每 30 秒（`AK_PODNET_STATS_SECS`，0 不打）打一行 `overlay stats (chacha20-poly1305): sent=… received=… dropped-auth=… dropped-replay=… dropped-other=… local-in=…`；认证失败、重放、明文包各自 10 秒最多打一行原因（带来源地址和这段时间里又丢了多少）。
  - 换密钥不停机：交换机每 2 秒读一次密钥文件，内容变了就换上（解析不了时保留原来的密钥并报错）。分三步，每一步在所有宿主机上都做完（文件用“写临时文件再 `mv`”整体替换，等几秒看到日志里的 `pod network keys reloaded`）再做下一步：① 文件改成“旧密钥、新密钥”两行（还用旧的发，两把都收）；② 改成“新密钥、旧密钥”（用新的发，旧的也还收，没改到的宿主机发来的包照收）；③ 只留新密钥。`AK_PODNET_KEY` 给的内容不能热更新。
  - MTU：Pod 网卡的 MTU 是 1500（以太网帧最多 1514 字节）。明文时 UDP 载荷最多 1514 + 8 = 1522 字节，加外层 UDP 和 IPv4 头是 1550 字节；加密后多 36 字节，UDP 载荷最多 1558、外层 IP 包 1586 字节。底层网络的 MTU 是 1500 时，大帧（明文时就已经是这样）由宿主机的 IP 层分片再重组，能用，但丢一个分片整个帧就丢了；底层 MTU 能开到 1600 以上（巨型帧）最好。交换机收包的缓冲区是 64 KiB，不会截断。
  - 代价：在开发机（4 vCPU 虚拟机）上一个核封加拆一个 1522 字节的包约 2.2 微秒（约 45 万包/秒，688 MB/s，`overlay_crypto::tests::throughput`）；一个帧经两台交换机来回一趟要封、拆各两次，约多 5 到 10 微秒。`scripts/podnet-crypto-test.sh` 最后用 Python 测的来回延迟（1426 字节的帧，经两台交换机和一个中继，中位数一百多微秒）主要是 Python 和调度的开销，两次运行之间的波动比加密的代价大，只能说明加密没有带来看得出的延迟。
  - 局限：密钥是全集群共用的预共享密钥，没有每台宿主机自己的身份——拿到密钥的任何一台宿主机都能冒充别的宿主机，也能解开所有宿主机之间的流量；没有握手、没有前向保密（密钥泄露后，录下来的旧流量都能解开），换密钥要手工做；包长度和收发时间照样看得见；发送方的系统时钟往回调过以后重启，对端会把它的新纪元当作重放（日志里 `replayed or too old`），等它的时钟追上或者重启接收方；重放状态只在内存里，接收方重启后、收到对方的新包认出它当前的纪元之前，录下来的旧包每个能被收下一次（内核节点每 10 秒发一次免费 ARP，这段时间一般很短）；同一台宿主机上交换机和内核节点之间（本地端口）还是明文 UDP，靠只监听在本机地址上保护。
- **Pod 网络的名字**：节点在 HELLO 里报 `podnet=l2`（内核，`AK_PODNET_NAME=名字` 时是 `l2/名字`）或 `podnet=host/<机器标识>`（模拟节点：它们的 Pod 地址在本机的回环网段 127.10.0.0/16 上，只有同一台机器能直连；标识取 `/etc/machine-id` 的前 12 位，`--host-id` 可以指定），Node 上有 `ak.agent/podnet` 标签（`/` 写成 `.`）。控制面只在两个节点的 Pod 网络名字一样时让调用方直连端点，否则经节点链路转过去（`service.route` 事件写着 `via the control plane`）。Agent 按 Pod IP 直连失败时（地址段一样、其实在别的宿主机上，比如另一台机器上的模拟节点），`http` / `tcp` / `udp` 自动改经控制面转发。
- 其他（IPv4 地址、解析到普通地址的域名）由节点自己连过去，`Host` 头写原来的主机名，另外写 `X-AK-Source: 命名空间/Pod 名`，接收方节点按它执行 NetworkPolicy。
- 一个 Pod 在等对方回应时（`http`，或等控制面回答），节点照样接自己服务型 Pod 的请求（从 Pod 网卡进来的连接和控制面转来的 `INVOKE`，由分发线程处理，等待的任务放开了大锁），所以两个节点互相调用不会互相卡住；请求发给本节点上某个 Pod 的 IP（或者节点地址）时就地运行那个 Pod 的程序（网卡发不回自己）。

控制面一侧：Node 的 `status.addresses` 有 `InternalIP`，在 Pod 网络里的节点 `spec.podCIDR` 是它的 /24（`10.244.3.0/24`；模拟节点是 `127.10.3.0/24`，在回环接口上按地址 bind）。Pod 绑定时控制面从节点的 /24 里分一个没被没结束的 Pod 占着的最小地址，`status.podIP` 就是它（节点不在 Pod 网络里时是节点地址），持久化，控制面重启后照旧。端口不再是节点级的：同一节点上的服务型 Pod 可以用同一个端口；节点的 /24 用完时新 Pod Pending（`node(s) have no free pod IP in their podCIDR`）。按节点地址访问时按端口找节点上的 Pod（老的用法）。

### 内存管理

- **内存表**：`pvh.rs` 读出 `hvm_start_info` 的整张内存表。`-m 512M` 时内核看到 511 MiB 可用内存（QEMU 留了最高的几页），`-m 6G` 时是 4 GiB 以下 2 GiB 加 4 GiB 以上 4 GiB 两段。HELLO 的 `mem_mb` 是可用内存总量。
- **帧分配器**（`mm.rs`）：一位一个 4 KiB 页的位图（放在堆上，64 GiB 内存也只要 2 MiB），先全部标成占用，再把类型 1（可用）的区间向内取整到页、标成空闲，然后把低 1 MiB（BIOS 数据区、启动信息、RSDP）、内核映像和启动信息所在的页重新标成占用。分配从高地址往低找（记住上次的位置，整字占满时一次跳 64 页），所以低处的大块连续内存在开机初期总是空着：L2 沙箱的模板和私有页池（物理 128–224 MiB）用 `mm::reserve` 整段拿走。还有物理连续分配（堆扩展用）和“1 GiB 以下”的分配（还在启动页表上时建页表用）。最多管 512 GiB。
- **页表**（`paging.rs`）：内核换上自己的四级页表。PML4 第 0 项是物理内存的恒等映射：`[0, 4 GiB)` 全部映射（不是可用内存的 2 MiB 块按不可缓存映射，留给 LAPIC、IOAPIC、PCI BAR），4 GiB 以上只映射可用内存；更高的 64 位 BAR 按需 `map_mmio`。前 64 MiB 用 4 KiB 页按段设权限：第 0 页不映射（空指针解引用直接缺页），`.text` 只读可执行，`.rodata` 只读不可执行，`.data`/`.bss` 和其余内存可写不可执行（W^X），引导栈、IST 栈、陷入栈下面各有一页不映射的保护页；64 MiB 以上用 2 MiB 大页、可写不可执行。打开 `EFER.NXE`、`CR0.WP`（内核也不能写只读页）、`CR4.PGE`（内核映射是全局页，换 CR3 不刷）、`CR4.SMEP`（内核态不能执行用户页），以及 `CR4.OSFXSR`（用户程序可以用 SSE，内核本身按软浮点编译、不碰 XMM 寄存器）。页表本身（PML4、PDPT、前 4 GiB 的 4 个 PD、前 64 MiB 的 32 个 PT）在内核映像的 .bss 里：L2 沙箱把内核映像复制成 guest 模板、guest 直接用同一个 CR3，guest 窗口 `[0, 64 MiB)` 里用到的页表必须落在映像里；4 GiB 以上的 PD 从帧分配器拿，guest 碰不到。
- **堆**（`heap.rs`）：还是有序空闲链表、释放时合并，开机先用映像里 32 MiB 的静态区域；帧分配器就绪后，静态区域放不下时向帧分配器要一段物理连续的页（至少 2 MiB）挂到第二条空闲链表上，所以堆能用满整台虚拟机的内存（自检里一次分配 40 MiB，堆从 32 MiB 长到 72 MiB）。两条链表分开是为了 L2 guest：guest 里设了 `arena_only`，只用静态区域。扩展出去的页不还给帧分配器。
- **空闲内存**：帧分配器里的空闲页加上堆里没用掉的部分，心跳的 `free_mb` 就是它，Node 的 `status.allocatable.memory` 跟着变。空闲内存不到总量的 10%（至少 16 MiB）时心跳带 `pressure=1`，Node 的 `MemoryPressure` 条件变成 True（`NodeHasInsufficientMemory`），调度器不再往这个节点放 Pod，相当于 kubelet 的 memory-pressure 污点。
- **缺页**：用户态的缺页杀掉进程（见下一节）；内核态的缺页打印原因（读还是写、没映射还是权限不对、取指令），落在保护页里且栈指针就在附近时报“内核栈溢出”，然后按“崩溃处理”停机。

**尚未完成**：没有按需分页、换出和写时复制的 fork（进程的页在装载和 `grow` 时就分配好）；堆扩展出去的页不归还；帧分配器只管 512 GiB 以下；没有 NUMA；内核的恒等映射没有地址空间随机化（KASLR）；SMAP 没开（系统调用经页表查物理地址访问用户内存，不直接解引用用户指针，所以暂时不需要）。

### 用户态进程和系统调用

Pod 可以不写 AgentScript，而是在 `binary` 里写一个 ELF 程序的路径（`args` 是参数），节点内核把它当作 ring 3 进程运行：

```yaml
spec:
  binary: /bin/hello            # 某个卷里的路径
  args: ["exit=7", "from-a-pod"]
  securityContext: {runAsUser: 1000, runAsGroup: 1000}
  volumes: [{name: bin, hostPath: {path: /opt/bin}}]
  volumeMounts: [{name: bin, mountPath: /bin, readOnly: true}]
```

- **程序从哪来**：路径在 hostPath / local 卷上时节点直接从磁盘读字节（宿主机上用 `akfs put 磁盘镜像 /opt/bin/hello 本地文件` 放进去）；在控制面的卷上（ConfigMap、Secret、PVC）时经 `FILE` 读文本，内容不是以 ELF 魔数开头就按 base64 解码（ConfigMap 里放 `base64 -w0 程序`）。AgentScript 仍然是默认；有 `binary` 时 `program` 可以不写。只有 HELLO 里带 `feat=usermode` 的节点（内核节点）能跑这种 Pod，调度器按它过滤。服务型 Pod（有端口）还不能用 `binary`。
- **地址空间**：每个进程一张 PML4（`paging::AddressSpace`），第 0 项抄内核的恒等映射（不带 U 位，处理系统调用时不用换 CR3），用户映射只能在 `[0x80_0000_0000, 0x8000_0000_0000)`（PML4 第 1–255 项，所有级别带 U 位）。静态 PIE 装在 `0x80_0040_0000`，栈顶在用户空间最高处往下 64 KiB（128 KiB 栈，下面不映射），`grow` 的堆从 `0x1000_0000_0000` 往上长。进程退出时页表和页全部还给帧分配器（自检检查一个字节都不漏）。
- **ELF 装载**（`elf.rs`）：ELF64、x86_64；`ET_DYN`（Rust 的 x86_64-unknown-none 默认产出的静态 PIE）处理 `R_X86_64_RELATIVE`（DT_RELA）和 DT_RELR，别的重定位类型说明不是静态程序，拒绝；`ET_EXEC` 的段必须在用户范围里（链接在 0x400000 这种传统地址上的程序装不进来，低 512 GiB 是内核的恒等映射）；有 `PT_INTERP` 的拒绝；可写又可执行的段拒绝；段的页按 PF_W / PF_X 设权限。栈按 SysV 的样子放 argc、argv、envp（Pod 的环境变量）、auxv（只有 AT_NULL）。
- **进入和返回**（`process.rs`）：“跑到陷入为止”。`enter` 关中断、装上进程的 CR3、恢复它的 x87/SSE 状态（`fxrstor`）、把调用点的栈指针和现场的地址记进每 CPU 数据、`swapgs`、`iretq` 进用户态（RFLAGS 只保留用户能改的位，强制 IF=1、IOPL=0）；SYSCALL（LSTAR）、CPU 异常和中断（都先 `swapgs`，经这个 CPU 的 TSS.RSP0 中转栈）都把寄存器存进进程的上下文，然后回到 `enter` 的调用点，返回 `Syscall` / `Preempt`（被中断打断）/ `Fault`，换回内核的 CR3、存下 x87/SSE 状态、恢复中断。SYSCALL 的 FMASK 清掉 IF/TF/DF/AC。回用户态统一用 `iretq`（系统调用之后也是，没用 SYSRET：避开 SYSRET 遇到非规范地址时在 ring 0 出 #GP 的坑，代价是每次系统调用多几十个周期）。进程之间没有共享的可写内存，看不到彼此的页。
- **调度**：一个任务一个进程，进程跑在这个 Pod 的任务线程里（见 3 节“中断、多核和调度”里的“用户态进程和调度器”）：用户代码在节点 agent 的大锁外执行，被 100 Hz 的时钟中断打断后回到线程、在内核里照常被抢占，几个用户程序在几个 CPU 上真正并行；每个时间片（10 ms）最多送一次输出、看一次控制面的消息。`process::Sched`（spawn / block / wake / next_ready）是早先的协作式 task 接口，现在只有自检用。
- **系统调用**（`syscall.rs`，约定和 Linux 一样：`rax` 编号，`rdi rsi rdx r10 r8 r9` 参数，返回负数是 -errno；编号是自己的，`kernel/user/src/lib.rs` 有封装）：`exit`、`write`（fd 1/2 → Pod 的日志，exec/attach 时实时送出）、`read`（fd 0 ← `kubectl attach/exec -i`）、`yield`、`sleep`（睡着时照常心跳、能被 CANCEL）、`grow`（类似匿名 mmap：清零、可写、不可执行）、`time`（开机毫秒 / unix 秒 / 本进程 CPU 微秒）、`tool`（调 agent 的工具：名字和 AgentScript 里的词一样，参数用 NUL 分隔，**按 Pod 的 caps 检查**，经过 tool.call Hook，结果写回用户缓冲区）、`random`、`getpid`、`getuid`，以及文件系统：`fs_read`、`fs_write`（按偏移，创建 / 截断 / 追加）、`fs_stat`、`fs_mkdir`、`fs_unlink`（文件或空目录）、`fs_readdir`、`fs_chmod`、`fs_chown`（只有 root）。文件系统调用的路径是 Pod 里的路径：在 hostPath / local 卷上时直接走内核 VFS、按 Pod 的 uid/gid 检查权限，只读挂载报 EROFS；在控制面的卷上时经 agent 的 file 工具，只支持整文件读写、追加、列目录和删除。所有指针都按进程页表逐页检查（没映射、不是用户页、写到只读页都是 -EFAULT），系统调用不会因为坏指针让内核缺页。
- **资源限制**：CPU 时间按 fuel 算（1 fuel = 10 µs，默认 100000 fuel = 1 秒，`resources.limits.cpu` 换算出的 fuel 也一样），超了杀掉（退出码 152）；时钟中断每 10 ms 把用户程序打断一次（`irq=poll` 不开周期时钟时用 10 ms 的 LAPIC 一次性计时器，向量 0xF0），死循环也停得下来。内存（映射的页 + 页表）不超过 `limits.memory`（没写时最多 256 MiB 或者空闲内存的一半）：`grow` 返回 -ENOMEM，装载或建栈就超了的以 OOMKilled 结束（退出码 137）。输出超过 Pod 的输出上限（64 KiB）杀掉。
- **退出码**：`exit(n)` 的 n 放进 RESULT 的 `code=`，就是 Pod 的 `containerStatuses[0].state.terminated.exitCode`；非 0 时 Pod 是 Failed。CPU 异常杀掉进程时退出码是 128 + 信号：缺页、#GP（特权指令 `cli`/`hlt`/`in`/`out`/`rdmsr`）是 139（SIGSEGV），非法指令 132，除零 136，日志里写着原因和地址（`segmentation fault: write to a read-only or protected page at 0x100000 (kernel memory) at rip=…`、`(null pointer)`、`(stack overflow)`），内核照常运行，下一个 Pod 照常跑。不是 ELF 的文件退出码 126。
- **用户态运行库**（`kernel/user`，独立的 cargo 包，不进根 workspace）：`#![no_std]`、`_start` 入口、`print!`、只增不减的堆（`grow`）、所有系统调用的封装；测试程序 `hello`（参数、环境变量、身份、标准输入、退出码）、`evil`（写/读/执行内核内存、空指针、特权指令、端口 I/O、MSR、栈溢出、死循环、要内存要到超限、把内核指针传给系统调用、读别的进程的地址）、`systest`（22 项系统调用自检，含文件系统）、`fsutil`（按顺序执行一串文件操作，集成测试用）。`kernel/build.rs` 在 OUT_DIR 里调 cargo 编前三个（`--locked`，清掉外层的 RUSTFLAGS 等环境变量），用 `include_bytes!` 嵌进内核做启动自检。

**尚未完成**：`binary` 的 Pod 没有 fork / exec / 线程 / 信号 / 管道，一个任务就是一个进程；系统调用编号是自己的，不兼容 Linux（Linux 的程序走下一节 OCI 镜像的 Linux 系统调用层）；没有 TLS（`PT_TLS` 被忽略）、没有 vDSO；动态链接不支持；服务型 Pod 还不能是用户程序；用户程序的文件操作在控制面的卷上只有整文件语义；`irq=poll` 又是 x2APIC 的机器上没有时间片计时器，那时死循环只能等下一次系统调用才被检查；用户进程只能被时钟中断打断，没有按时间的 CPU 份额（和 AgentScript 任务一样按优先级和时间片轮转）。

### OCI 容器镜像（`oci/`、`linux.rs`、`crates/ak-linux`）

Pod 没写 `program` / `binary`、`containers[0].image` 又不是 akd 自己输出的 `agentscript` 时，就是镜像容器（`oci::parse_pod`，TaskSpec 的 `image`）。以前带 `image: busybox` 加 `program` 的清单照旧是 AgentScript。

```yaml
spec:
  restartPolicy: OnFailure                  # 镜像容器没写时和 Kubernetes 一样是 Always
  imagePullSecrets: [{name: regcred}]
  containers:
  - name: app
    image: registry.example.com/tools/hello:1.0   # 或者 名字@sha256:…
    imagePullPolicy: IfNotPresent           # tag 是 latest / 没写 tag 时默认 Always，其余 IfNotPresent
    command: [/bin/hello]                   # 盖过 Entrypoint（同时丢掉 Cmd）
    args: ["x", "7"]                        # 只写 args 时盖过 Cmd、留下 Entrypoint
    workingDir: /work                       # 盖过 WorkingDir；镜像里没有就建
    env: [{name: GREETING, value: hi}]      # 盖过镜像 Env 里的同名变量
```

**拉取（akd，`oci/mod.rs`、`oci/registry.rs`、`oci/layer.rs`）**：内核里没有 TLS，akd 本来就有 HTTPS 出站，所以由 akd 拉（kubelet 的那一半在控制面）。调度器选好节点、绑定之前调 `oci::prepare`：
1. 镜像名按 Docker 的规则补全（`busybox` → `docker.io/library/busybox:latest`，访问 `registry-1.docker.io`）；`localhost`、`127.*`、`[::1]` 和 `--insecure-registry` 列出的仓库走明文 HTTP，其余 HTTPS（Mozilla 根证书加 `--egress-ca`）。
2. 按 Registry v2 取清单（`Accept` 里写 OCI index / Docker manifest list / OCI manifest / Docker manifest v2）；是索引就挑 `linux/amd64`（没有时报出索引里有哪些平台），再取那个清单。按摘要取的清单要和摘要对上，按 tag 取的要和 `Docker-Content-Digest` 对上。`imageID` 是最上层（索引或清单）的摘要，和 kubelet 报的一样。
3. 认证：401 的 `WWW-Authenticate: Bearer realm=… service=… scope=…` 换令牌（有凭据时带 Basic），或者直接 Basic；凭据来自 Pod 的 `imagePullSecrets`（`kubernetes.io/dockerconfigjson` 的 `.dockerconfigjson`，或者老的 `.dockercfg`；`auths` 里按仓库主机找，`index.docker.io` / `registry-1.docker.io` 都算 `docker.io`；`auth` 或者 `username` + `password`）。跟随 307 之类的重定向（Docker Hub 的 blob 在 CDN 上），换了主机就不带 Authorization。
4. 配置（Entrypoint、Cmd、Env、WorkingDir、User；`os` 不是 linux、`architecture` 不是 amd64 的拒绝）和各层都是 blob：每个都算 SHA-256、和摘要比，对不上就失败（`layer digest mismatch: expected …, got …`）；校验过的按摘要存在 `--image-cache`（默认 `--data-dir` 下的 `images/`，都没有时在临时目录）的 `blobs/sha256/`，下次先读缓存（再校验一遍）。
5. 层：gzip（自己的 inflate，`inflate.rs`，有解压上限）或者不压缩的 tar（ustar、GNU 长名字、PAX 的 path / linkpath / size）；按顺序叠成一棵树（`layer::Rootfs`）：`.wh.名字` 删掉下层的同名项，`.wh..wh..opq` 清空下层的这个目录，路径里的 `..` 和绝对路径被清理，硬链接、符号链接、权限、uid/gid 都保留；zstd 的层拒绝。叠好的树写成根文件系统归档（`ak_linux::archive`，`AKROOT01`：目录、文件、符号链接、硬链接，父目录在前），按内容的摘要存进缓存；“这些层 → 归档”也记一笔（`chains/`），同样的层不用再解压。镜像配置的 `User` 是名字时在镜像的 `/etc/passwd`、`/etc/group` 里找。
6. 拉取在后台线程里跑，不拿集群状态的锁；这段时间 Pod 是 Pending，容器状态 `waiting: ContainerCreating`。失败时 `waiting: ErrImagePull`（message 是原因），之后按 5 秒起、翻倍、最多 2 分钟重试，等待期间 `ImagePullBackOff`；事件有 `Pulling`、`Pulled`（摘要、用时、根文件系统大小）、`Failed`、`BackOff`。`Always` 每次启动容器都重新解析清单（blob 有缓存，不重新下载），`IfNotPresent` 拉过一次就用，`Never` 只用已经拉过的（没有时 `ErrImageNeverPull`）。

**下发（RUN 的 `img=`、`IMAGE`）**：RUN 的 `bin=` 是按 Kubernetes 规则合好的 argv[0]、`args=` 是其余参数，`img=` 一行一项：`rootfs sha256:…`（归档的摘要）、`size`、`image 名字@摘要`、`cwd`、`remote 路径 ro|rw`（落在控制面的卷）；环境变量是镜像的 Env，Pod 的 env 盖在上面，再加 `HOSTNAME`=Pod 名；`uid=` / `gid=` 是 runAsUser / runAsGroup，没写时用镜像的 User。节点按摘要发 `IMAGE task= digest= off=` 分块要归档（一块 384 KiB，ANSWER 的文本是 `总长\nbase64`；akd 只给这个节点上正在跑、用这个归档的任务），收齐后自己再算一遍 SHA-256，对不上就失败；校验过的归档按摘要缓存在节点内存里（最多 96 MiB，最近用的留下），下一个用同一镜像的 Pod 不用再传。节点的 HELLO 带 `feat=oci`（节点标签 `ak.agent/feat.oci=true`），调度器只把镜像 Pod 放到这样的节点上，模拟节点没有；放不下时 FailedScheduling 写着 `node(s) cannot run container images (no feat.oci)`。

**运行（内核 `linux.rs`，Linux x86_64 系统调用层）**：`ProcSpec.image` 有值时 `KernelProcs::run` 交给 `linux::run`：
- 归档解成这个 Pod 自己的内存文件系统（`ak_linux::memfs`，相当于容器的可写层，新写的内容最多 64 MiB，Pod 结束就扔掉）；Pod 的卷挂在上面：hostPath / local 走内核 VFS（按 Pod 的 uid/gid 查权限），ConfigMap、Secret、PVC、emptyDir、ServiceAccount 令牌经 agent 的 file 工具整文件读写（ConfigMap、Secret 只读，写报 EROFS）。
- 命令按 PATH（镜像 Env 里的，没有时用默认值）找，`/` 开头的原样用；装载用 `elf::load_linux`：静态 PIE 装在 `0x80_0040_0000`，**不做重定位**（和 Linux 一样，静态 PIE 自己的启动代码做：glibc 的 `_dl_relocate_static_pie`、musl 的 rcrt1）；ET_EXEC 的段必须在用户地址范围里；有 `PT_INTERP` 的报“动态链接不支持”；可写又可执行的段拒绝。初始栈和 Linux 一样：argc、argv、envp、auxv（AT_PHDR / AT_PHENT / AT_PHNUM / AT_PAGESZ / AT_ENTRY / AT_BASE / AT_UID… / AT_RANDOM / AT_HWCAP / AT_CLKTCK / AT_EXECFN / AT_SECURE）。栈 8 MiB，mmap 从栈下面 16 MiB 往下分，brk 从程序末尾往上长；页在第一次访问时缺页补上（清零的页），每次进用户态把进程的 FS 基址写进 `IA32_FS_BASE`。
- 系统调用按 Linux 的编号分发（`ak_linux::nr`，返回负的 errno）：`read` `write` `pread64` `pwrite64` `readv` `writev` `open` `openat` `creat` `close` `stat` `lstat` `fstat` `newfstatat` `statx` `lseek` `getdents64` `access` `faccessat` `faccessat2` `mkdir` `mkdirat` `rmdir` `unlink` `unlinkat` `rename` `renameat` `renameat2` `link` `linkat` `symlink` `symlinkat` `readlink` `readlinkat`（`/proc/self/exe`）`chmod` `fchmod` `fchmodat` `chown` `lchown` `fchownat` `truncate` `ftruncate` `utimensat` `fsync` `chdir` `fchdir` `getcwd` `umask` `dup` `dup2` `dup3` `pipe` `pipe2` `fcntl`（F_DUPFD / F_GETFD / F_SETFD / F_GETFL / F_SETFL / 锁）`ioctl`（TCGETS 等终端请求 → ENOTTY，FIONBIO、FIOCLEX）`poll` `ppoll` `select` `pselect6`（有效的描述符都算就绪）`mmap`（匿名和文件，文件映射是私有副本）`munmap` `mprotect` `brk` `madvise` `mremap`（ENOMEM）`arch_prctl`（ARCH_SET_FS / ARCH_GET_FS）`set_tid_address` `set_robust_list` `rseq`（ENOSYS）`futex`（只有一个线程：WAIT 值对得上时 ETIMEDOUT，WAKE 返回 0）`rt_sigaction` `rt_sigprocmask` `sigaltstack`（只记下来）`kill` `tkill` `tgkill`（给自己发按默认动作结束进程）`exit` `exit_group` `getpid` `gettid` `getppid` `getuid` `geteuid` `getgid` `getegid` `setuid` `setgid` `getgroups` `setpgid` `getpgrp` `getpgid` `getsid` `setsid` `uname`（节点名是 Pod 名）`sysinfo` `getrlimit` `setrlimit` `prlimit64` `getrusage` `times` `clock_gettime` `clock_getres` `clock_nanosleep` `gettimeofday` `time` `nanosleep`（睡着时照常心跳、能被 CANCEL）`sched_yield` `sched_getaffinity` `getrandom` `statfs` `fstatfs` `prctl`（PR_SET_NAME 等）`alarm` `setitimer` `getitimer`（不触发）`socket`（EAFNOSUPPORT）`clone3`（ENOSYS，glibc 退回 `clone`）`fork` `vfork` `clone`（不带 CLONE_THREAD / CLONE_VM）`execve` `wait4` `waitid`。别的编号打一行日志、返回 ENOSYS。所有用户指针都经 VMA 检查和缺页补页，坏指针返回 EFAULT。
- 进程：`fork` / `vfork` / `clone` 复制整个地址空间（没有写时复制）、文件描述符表（打开的文件共享偏移）、FS 基址，然后**子进程先跑完**，父进程才从 fork 返回（同一个任务线程里递归地跑，最多嵌套 24 层），`wait4` / `waitid` 拿到子进程的退出状态（已经退出的子进程排着队）。`execve` 换掉地址空间、关掉 CLOEXEC 的描述符、复位信号处理。所以 `sh -c "a; b"`、`a && b || c`、`a | b | c`（写端先写完进管道的缓冲，读端再读）、重定向都行，父子进程不能同时跑：管道两头要来回对话的程序会卡住（读到结束）。Pod 里的 pid 从 1 开始。
- 资源和结果：整个 Pod 的 CPU 时间按 fuel 算（所有进程加起来，1 fuel = 10 µs；镜像容器没写 `fuel` 时给上限 10,000,000，即一次运行 100 秒 CPU，`limits.cpu` 照样封顶），超了以 152 结束；内存上限（`limits.memory`，没写时 256 MiB 或空闲内存的一半）对每个进程链算；输出超过上限杀掉。标准输出和标准错误都进 Pod 日志，镜像容器总是实时送上来（`kubectl logs` 看得到跑到现在的输出）；退出码是 `exitCode`，非 0 时 Pod 是 Failed，`terminated.message` 是节点报的原因（`process exited with code 7`、段错误的地址）；被 CPU 异常杀掉是 128 + 信号；找不到程序 127，不能执行（不是 ELF、动态链接、链接地址在用户空间外）126。
- `restartPolicy`：Always（镜像容器的默认）和 OnFailure 的容器退出后 Pod 回到 Pending，容器状态 `waiting: CrashLoopBackOff`（10 秒起翻倍、最多 5 分钟，跑满 10 分钟才退出的从头算），到时间再调度、再发 RUN；`restartCount` 加一，`lastState.terminated` 是上一次的退出码和原因，有 `BackOff` 事件；重启不算节点掉线重排的次数。Deployment 的 Pod（模板里是 Always）因此一直在跑。

**kubectl**：`kubectl run NAME --image=… [--restart=Never] [--command] -- …` 发 JSON，直接能用；`kubectl create deployment|job|cronjob NAME --image=… -- …` 发 protobuf，`pb.rs` 认 Pod、Deployment、Job、CronJob（Pod 模板里的容器：name、image、command、args、workingDir、ports、env、resources、volumeMounts、imagePullPolicy、stdin、tty；PodSpec 的 restartPolicy、nodeSelector、serviceAccountName、nodeName、imagePullSecrets……）。

**测过的程序**（`scripts/oci-test.sh`，测试里现场编译）：gcc `-static-pie` 的 glibc 程序（`scripts/oci-progs/ocibox.c`：一个多合一的小工具，echo / cat / ls -l / env / pwd / id / uname / mkdir / rm / write / stat / sleep 和一个只支持 `-c` 的小 sh：`;` `&&` `||` `|` `>` `>>` `<`、引号、`$VAR` / `$?`，用 opendir/readdir、fork/execvp/waitpid、pipe/dup2）；Rust 标准库程序（`rustc -C target-feature=+crt-static`，`scripts/oci-progs/rhello.rs`：参数、环境变量、读文件、堆、`process::exit`）；本机 nix 里的静态 busybox 1.37 是链接在 0x400000 的 ET_EXEC，装不进来，Pod 以 126 结束、message 写着原因（`segment at 0x400000 is outside user space …`）。Rust 的 `std::thread::spawn` 拿到 EAGAIN（没有线程）。

**还没有做的**：线程（带 CLONE_THREAD 的 clone 返回 EAGAIN：Go 程序、要开线程的程序跑不了）、信号投递到处理函数（只记下 sigaction；给自己发信号按默认动作）、socket 和网络（服务型 Pod 不能用镜像）、动态链接（没有 ld.so）、vDSO、`/proc` 和 `/dev`（只有 `/proc/self/exe` 的 readlink）、写时复制的 fork 和父子进程并发、`mprotect(PROT_NONE)` 对已经分配的页只是去掉写权限（守护页读得到）、链接在低地址的非 PIE 程序（低 512 GiB 是内核的恒等映射，要做 KPTI 那样每次进出内核换 CR3 才放得下，大多数发行版的 busybox 和 Go 程序都是这种）、zstd 的层、镜像签名和策略（cosign / 只许某些仓库）、拉取的进度和并发上限、在节点上拉取（镜像总是经控制面链路送，串口链路在 TCG 下大约 100 KB/s，大镜像要用 virtio-net 链路）、归档整个放在节点内存里（最大 512 MiB）、多个容器（只看 `containers[0]`，没有 init 容器和 sidecar）、`kubectl logs --previous`、`terminationMessagePath`、探针、`lifecycle`、`securityContext` 里除了 runAsUser / runAsGroup 以外的字段、ephemeral-storage 的限制；拉取状态和 imageID 在 akd 的内存里（高可用切换主副本或 akd 重启后要重新解析一次清单；blob 缓存在磁盘上还在）。

### 设备

开机时找到的设备都在启动日志的 `[dev]` 一行，HELLO 的 `dev=` 里报给控制面，变成节点标签 `ak.agent/dev.<名字>=true`（`virtio-net`、`virtio-net-pod`、`virtio-blk`、`virtio-rng`、`virtio-vsock`、`acpi`、`lapic-timer`）；内核能力在 `feat=` 里（`usermode`、`elf64`、`akfs2`、`vfs`），标签 `ak.agent/feat.<名字>=true`，`nodeSelector` 可以直接选。

- **virtio 1.x modern 传输层**（`virtio_pci.rs`）：解析 PCI 能力表里的 virtio 能力（通用配置、通知、设备配置区），映射内存 BAR（4 GiB 以上的用 `map_mmio`），协商特性（必须有 VIRTIO_F_VERSION_1），队列内存从帧分配器拿，轮询（不开 MSI-X）。virtio-net / virtio-blk 还是 legacy 的 I/O 端口接口。
- **virtio-rng**（`virtio_rng.rs`，`-device virtio-rng-pci`，`run-node.sh` 默认带）：开机取 256 字节给内核随机数生成器（`rng.rs`，ChaCha20 密钥流，每次取完用输出换掉密钥）做种子，每启动一个用户进程再补 32 字节；另外混进 RDSEED / RDRAND 和 TSC 抖动。用户程序用系统调用 `random` 取。
- **virtio-blk** 协商 VIRTIO_BLK_F_FLUSH，akfs v2 的日志提交点前后各刷一次盘。
- **ACPI**（`acpi.rs`，和读 MADT 的是同一个模块，按签名找 `FACP`）：RSDP 来自 PVH 启动信息，没有就扫 BIOS 区；RSDT / XSDT 里找 FADT，记下 PM1a/PM1b 控制寄存器、SMI 命令端口和 ACPI_ENABLE、复位寄存器；在 DSDT 的 AML 里找 `Name(_S5_, Package(){…})` 取 SLP_TYPa/b。关机：没开 ACPI 模式先往 SMI 命令端口写 ACPI_ENABLE，再往 PM1 控制寄存器写 `SLP_TYP << 10 | SLP_EN`；重启：复位寄存器（QEMU q35 是 I/O 端口 0xCF9 写 0x0F），不行就用 8042 的复位线。`akctl node poweroff 节点` / `akctl node reboot 节点`（API `POST /nodes/<名>/power?action=off|reboot`，要 nodes 的 create 权限）让控制面发 `POWER`，节点回 `POWERED`（记成节点事件）后经 ACPI 关机，QEMU 正常退出（退出码 0；`-no-reboot` 时重启也退出）。
- **virtio-vsock**（`virtio_vsock.rs`）：控制面链路的第三种走法。QEMU `-device vhost-vsock-pci,guest-cid=N`（宿主机要有 `/dev/vhost-vsock`），内核命令行 `vsock=端口`（连宿主机 CID 2）或 `vsock=CID:端口`；宿主机上 `scripts/vsock-bridge.py --port 端口 --to 网关地址` 在 AF_VSOCK 上监听、把每条连接转到 akd 的节点网关（TCP）。`run-node.sh` 设 `AK_LINK=vsock`（`AK_VSOCK_PORT`、`AK_VSOCK_CID`）。驱动只做客户端：REQUEST 建连，RW 收发，按对方通告的 `buf_alloc` / `fwd_cnt` 做信用流控，消费了一半接收缓冲区就发 CREDIT_UPDATE，对方 RST / SHUTDOWN 或事件队列报告传输复位时一秒后重连；和 TcpLink 一样，没连上时输出先攒着（最多 1 MiB）。

**尚未完成**：vsock 链路在开发机上没跑过（没有 `/dev/vhost-vsock`），CI 的 `kernel` job 先尝试 `modprobe vhost_vsock`，有设备时 `kernel-test.sh` 才测它，没有时明确写 SKIP；virtio-rng / vsock 只有 modern 接口、virtio-net / blk 只有 legacy 接口；virtio-rng 和 vsock 是轮询的（virtio-net / blk 用 MSI-X，串口经 IOAPIC）；ACPI 只解析关机和重启用到的部分，没有 AML 解释器（`_S5_` 是按字节模式找的，`_PTS` 之类的方法不执行），没有休眠（S3）、电源按钮事件和热插拔。

### 文件系统（akfs v2）和 VFS

节点磁盘上的 akfs v1（只有平铺文件名）换成了 akfs v2（`crates/ak-proto/src/akfs2.rs`，内核、单元测试和宿主机工具 `akfs` 共用一份代码）：

- **布局**（块 4 KiB）：块 0 超级块（`AKFS0002`、各区位置），块 1 崩溃记录（见下一节），日志区（一个头块 + 载荷块，磁盘的 1/64，32–1024 块），块位图，inode 表（128 字节一个：类型和权限、链接数、uid、gid、大小、修改/改变时间、12 个直接块、一级和二级间接块，单文件最大约 4 GiB），数据区。目录的内容是一串 (inode 号, 类型, 名字) 项，整个读出来、整个写回去。
- **目录、属主、权限**：真正的目录（`mkdir`、删空目录、`readdir`），每个文件和目录有 uid、gid 和 rwx × 属主/组/其他；路径上每一级目录要有搜索（x）权限，建/删要对上级目录有 w+x，读要 r、写要 w，`chmod` 只有属主和 root，`chown` 只有 root，uid 0 不受权限位限制。节点 agent 按 Pod 的 `securityContext.runAsUser` / `runAsGroup`（Pod 级或 `containers[0]` 的，RUN 的 `uid=` / `gid=`，默认 root）做 file 工具和用户进程的文件操作。任务开始前 agent 以 root 建好挂载的根目录：hostPath（DirectoryOrCreate）0755、local-path 卷 0777（和 local-path-provisioner 一样，非 root 的 Pod 也能写）。
- **崩溃安全**：每个操作是一个事务。文件和目录的数据总是写到新分配的块上（写时复制），旧块提交后才释放；改过的元数据块（inode 表、间接块、位图）先攒在内存里，提交时写进日志载荷区 → 刷盘 → 写日志头（带所有载荷的校验和，这一写就是提交点）→ 刷盘 → 写回原位 → 刷盘 → 清掉日志头。挂载时日志头有效就重放（幂等）。崩在提交点之前：新分配的块在盘上的位图里还是空的，等于什么都没发生；之后：重放补完。出错（比如写到一半没空间）时整个操作撤销，什么都不留下。单元测试在**每一次磁盘写入处**模拟断电（整块写入、或者只写了前几个扇区）重新挂载，检查一致性（每个用到的块恰好被引用一次、位图和引用完全一致、没有孤儿 inode）和原子性（每个文件要么是旧内容要么是新内容）；`kernel-test.sh` 在真的 QEMU 里一边写一边随机时刻 `kill -9`，重新开机后检查，重复三轮。
- **兼容旧盘**：挂载时看到 v1 的魔数就迁移：先把所有文件读进内存（最多 64 MiB，再多就拒绝挂载、不动磁盘，提示先把文件拷出来再重新格式化），格式化成 v2，按原来的路径写回去（`/hostpath/data/a.txt` 变成目录下的文件），属主 root、权限 0644。空盘（或者不认识的内容）直接格式化。
- **VFS**（`kernel/src/vfs.rs`）：挂载表按最长前缀找文件系统：`/` 是磁盘上的 akfs v2，`/run` 是 4 MiB 内存块设备上的 akfs v2（没有磁盘的节点也有，重启就没了）。`FileSystem` trait 是 stat / read_at / write_at / write_file / mkdir / remove / readdir / chmod / chown / walk_files；agent 的 `Platform::disk_*`（hostPath、local 卷的 file 工具）和用户进程的文件系统调用都走它，同一个文件两边看到的属主、权限和内容一样。`files` 工具在有真正目录的文件系统上列一层（子目录带 `/`，空目录也看得到）。删除 local PV（`DISKRM`）时先删文件再从深到浅删目录。
- **宿主机工具** `akfs`（`cargo build --release` 产出 `target/release/akfs`）：`mkfs`、`put 镜像 磁盘路径 本地文件 [--mode 755] [--uid N]`、`get`、`mkdir`、`ls`、`fsck`（重放没做完的日志后检查一致性）、`crash`（读崩溃记录）。镜像不能同时被 QEMU 打开。
- 启动日志：`[disk] virtio-blk 64 MiB, akfs: 3 file(s), 2 dir(s), 12 KiB used (v2, journaled, flush)`，格式化、迁移、重放各有一行。

**尚未完成**：没有硬链接、符号链接、重命名、文件锁、设备文件；目录整个读写（几千项以上会慢）；没有页缓存（每次读都下到设备，只缓存元数据块）；一次操作改的元数据块不能超过日志的容量（小盘上一次写的文件大约在几百 MiB 以内）；用户进程打开文件没有文件描述符和偏移（每次系统调用带路径），没有 `mmap` 文件；`atime` 不记；权限没有 ACL、setuid、粘滞位的语义（位能设、不检查）；控制面那一侧的卷（PVC、ConfigMap）没有属主和权限，`runAsUser` 只对节点磁盘上的卷生效。

### 崩溃处理

内核 panic 或内核态 CPU 异常时（`crash.rs`）：打印异常名和错误码、缺页原因（空指针、内核栈溢出踩到保护页、读写哪个地址）、所有通用寄存器和 CR3，按帧指针回溯调用栈（内核用 `-C force-frame-pointers=yes` 编译，打印返回地址，用 `addr2line -e ak-kernel 地址` 换成源码行），同样的文字写进一块静态缓冲区（崩溃路径上不分配内存）。有磁盘时把它编码进磁盘的崩溃记录块（akfs v2 的块 1，直接写设备，不经过文件系统），然后经 isa-debug-exit 退出（panic 0x7e、异常 0x7f）。下次开机挂载磁盘时读出还没报告的记录，打在控制台上；节点注册（WELCOME）后发 `CRASH node=… text=…`，控制面记一条节点事件（`node.crash`：`previous boot crashed: CPU exception 14 (page fault) …`），`akctl node crash 节点`（API `GET /nodes/<名>/crash`）看完整的寄存器和调用栈，然后节点在记录块上标记已报告。宿主机上 `akfs crash 镜像` 也能读。`crashtest=null|stack|panic` 故意崩溃（测试用）。

**尚未完成**：回溯只有地址没有符号（内核里没带符号表）；没有磁盘的节点只有控制台输出；崩溃时不自动重启（QEMU 带 `-no-reboot`，由外面的编排决定是否重启）；崩溃路径本身再出错时直接停机；控制面只保留每个节点最近一次的完整记录（在内存里，不持久化）。

### 嵌套虚拟化

目标形态：物理机（L0）→ 本内核作为 L1 hypervisor → 在 L1 里为每个 Agent 任务启动 L2 microVM，获得硬件级隔离。

现在做到：

- CPUID 检测 VMX / AMD-V 和“是否运行在 hypervisor 之上”（`nested`）；
- **AMD**（`svm.rs`）：开 `EFER.SVME`、设 `VM_HSAVE_PA`，建 VMCB（拦截 `VMRUN`/`VMMCALL`/`HLT`/`SHUTDOWN`，ASID 1）和四级嵌套页表（NPT），`VMRUN` 进 guest；
- **Intel**（`vmx.rs`）：`VMXON` 后 `VMCLEAR`/`VMPTRLD` 一个 VMCS，控制位按能力 MSR（含 TRUE 系列）调整，开二级控制里的 EPT 和 HLT 退出，宿主状态取当前 CR0/CR3/CR4、段、GDTR/IDTR，`VMLAUNCH` 进 guest、`VMRESUME` 继续；
- 两条路径跑同一个 L2 guest（`l2.rs`）：第二层页表只把 guest 物理 `[0, 64 KiB)` 映射到内核里一块专用缓冲区；L2 跑 32 位保护模式、开 4 MiB 大页分页，执行三步：
  1. 算 1+2+…+100 后做 hypercall（`vmmcall` / `vmcall`）→ 内核收到退出，检查 guest 的 EAX 是 5050；
  2. 读 guest 物理 `0x400000`（guest 自己的页表有映射，第二层页表没有）→ 内核收到 `NPF` / `EPT_VIOLATION` 退出，故障地址正是 `0x400000`，说明 L2 碰不到 L1 的内存；
  3. `hlt` → `HLT` 退出。
  三步都对才算 `l2=pass`。每次启动都跑一遍，耗时可以忽略。
- 上报给控制面：`vmx=on|off|unsupported|locked|failed`（字段名沿用 v0.1，含义是“硬件虚拟化是否已开启”，Intel 和 AMD 都算）、`virt=vmx|svm|none`、`l2=pass|fail|skip`。这三个值都是 Node 标签，`nodeSelector` 可以直接选，例如 `{virt: svm, l2: pass}`；`requireVmx` / `nodeSelector: {vmx: on}` 仍然可用。

### L2 沙箱运行时（`runtimeClassName: l2`）

Pod 写 `runtimeClassName: l2` 时，任务不在 L1 里执行，而是放进一个 L2 guest（`kernel/src/sandbox.rs`）：

1. **fork 内核（写时复制）**：运行时装上时（开机，节点还没收到任务和令牌）把整个内核映像（代码、数据、32 MiB 堆，约 35 MiB）复制一次到一块专用物理内存（宿主物理 128 MiB 起的 64 MiB）作为模板。每个任务的第二层页表（AMD NPT / Intel EPT，4 KiB 粒度）把 guest 物理 `[0, 64 MiB)` **只读**地映射到模板；guest 第一次写某页时退出到 L1，L1 从模板后面 32 MiB 的私有页池拿一页、复制模板内容、改成可写再继续（Intel 上随后 `INVEPT`）。任务结束后私有页全部收回，下一个任务从干净的模板开始。自检任务只复制了 352 KiB（其中约 330 KiB 是 L1 要写的任务区和邮箱），而不是 35 MiB。guest 看到的地址和 L1 一模一样，所以直接复用内核自己的页表、GDT、IDT 和 AgentScript 解释器，不需要单独的 guest 镜像。
2. 把程序、caps、燃料等写进 guest 副本里的任务区，guest 以 64 位长模式从 `guest_main` 进入，在 L2 里**重新编译并执行**程序（L1 只做一次预检和 task.start Hook）。
3. **工具调用走 hypercall**：guest 把 `kv@ / kv! / ask / call / notify / node / clock / env@` 请求写进自己的邮箱，执行 `vmmcall` / `vmcall` 退出；L1 把请求交给 ak-agent 的 TaskHost 处理，tool.call Hook、kv 记忆、ask、Service 调用全部照常，再把结果写回邮箱继续运行。长任务的心跳也经 hypercall 回到 L1。
4. 任务结束时 guest 发 DONE hypercall 交回输出、燃料、结果。

隔离：guest 碰不到 L1 的内存（第二层页表里没有，越界即 NPF / EPT violation，任务失败）；端口 I/O 和 MSR 访问全部拦截（guest 的 COM1 输出由 L1 模拟并转到控制台，方便看 guest 的 panic 信息，其他端口一律让任务失败）；每个任务都从同一份开机时的模板开始，写过的页是自己的私有页，任务之间不共享可写的 guest 内存；guest 看到的是开机时的内核快照，看不到 L1 现在的内存（别的任务的数据、kv 记忆、令牌都不在模板里）。一个任务写超过 32 MiB 就失败。VMRUN / VMLAUNCH 不保存 guest 的通用寄存器，L1 在每次退出时存下、进入前放回。

模板和私有页池这段固定的物理内存（128–224 MiB）在运行时装上时从帧分配器整段拿走（`mm::reserve`），guest 里的堆只用内核映像里的静态区域（`HEAP.arena_only()`）；复制内核映像做模板时跳过不映射的保护页。

节点只有在 L2 自检通过、内存 ≥ 224 MiB 时才装上这个运行时并上报 `l2=pass`；调度器只把 `runtimeClassName: l2` 的 Pod 放到这样的节点。不认识的 runtimeClassName 直接拒绝。

多核节点上：硬件虚拟化只在启动处理器上打开（VMXON / `VM_HSAVE_PA` 和 VMCS / VMCB 都在它上面），所以 L2 任务的线程绑在启动处理器上，别的任务照样在其余 CPU 上并行；L2 guest 一直关着中断，外部中断留到 VM 退出以后由 L1 处理（VMX 退出后 RFLAGS 是关中断的，L1 恢复成进去之前的样子），两次退出之间这个线程照样能被抢占。

**尚未完成**：一个节点同时只有一个 L2 guest（沙箱的模板、私有页池和第二层页表都只有一份，第二个 L2 任务排队等它，而且只在启动处理器上跑）、单 vCPU、没有设备和中断注入；模板不会随内核更新（只在开机时拍一次）。

验证方式见 `scripts/nested-test.sh`：有 `/dev/kvm` 时用 `-accel kvm -cpu host`，没有时用 QEMU TCG 的 `-cpu max`（它模拟 AMD-V 和 NPT）。CI 里两种都跑：`test + smoke` job 跑 TCG，`nested virtualization (KVM)` job 在 GitHub 的 AMD EPYC 机器上（`kvm_amd nested=1`）跑真正的 KVM 嵌套。GitHub 分配的机器有时是 AMD EPYC、有时是 Intel Xeon，两条路径哪个被分到就验证哪个。

## 4. AgentScript（ak-vm）

任务和 Hook 都是 AgentScript 程序：一个很小的 Forth 方言，编译成字节码后在内核里解释执行。

选择 Forth 方言的理由：编译器和解释器都很小（无 GC、`no_std`，适合内核），语义完全确定，沙箱边界清楚，LLM 也很容易生成。

**值**：64 位整数、浮点数（`1.5`、`1e3`；整数和浮点混算时按浮点）、字符串、列表、映射（键是字符串，按键排序）。
列表和映射是不可变值：`push`、`put` 这类词产生新值（只有一个引用时原地改，写时复制），所以 `dup` 以后改一份不影响另一份。
每个容器记着自己占的字节数，内存上限按它算（嵌套的字符串也算进去）。错误值是带 `error`（消息）和 `kind`（`tool` / `throw` / `vm`）的映射，工具错误还有 `tool`。

**词**（内置，`ak-vm/src/words.rs`）：

| 类别 | 词 |
|---|---|
| 栈 | `dup drop swap over rot pick depth .s` |
| 算术、比较 | `+ - * / mod = < > not and or`（`=` 里 1 和 1.0 相等，`<` `>` 也比较字符串）、`floor ceil round sqrt pow`、`num int float str type` |
| 输出 | `emit . cr` |
| 字符串 | `cat len split join find replace slice upper lower trim starts? ends? contains?`，正则 `match?`（有没有匹配）和 `match`（`[ 整个匹配 分组1 … ]`，没匹配上是空列表） |
| 列表、映射 | `[ … ]`、`{ 键 值 … }`、`get get-or has? put push pop del keys values sort reverse range`，`cat` 也能拼列表、合并映射，`len` 是元素个数，负下标从末尾数 |
| JSON | `>json`（值 → 文本）、`json>`（文本 → 值；`true` / `false` 是 1 / 0，`null` 是空串；浮点总带小数点或指数，所以来回转换类型不变） |
| 异常 | `try … catch … end`（出错时栈回到 `try` 时的深度，错误值放在栈顶，跳到 `catch`）、`throw`（字符串包成错误值）、`error`（造一个错误值不抛）、`error?` |
| Hook | `event`：完整的事件内容（映射，任务里是空映射） |

**控制**：`if else then`、`begin until`、`begin … while … repeat`、`do loop` 和 `i`、`for … next`（遍历列表的元素、映射的键和值、字符串的字符，`i` 是下标）、`: 名字 … ;`、`recurse`、`exit`（跳出循环和 `try` 时一并收回）。

**命名值**：`值 -> 名字` 绑定，之后写 `名字` 取值。顶层绑定的是整个程序的命名值，词里能读能改；词里绑定一个顶层没有的名字是这个词自己的局部值（每次调用一份，递归也对）。名字不能和关键字、内置的词、工具重名，可以遮住标准库的词。

**标准库**（`ak-vm/src/prelude.ak`，AgentScript 写的，每个程序前面都会载入）：`nip tuck -rot 2dup 2drop ?dup neg abs min max <> <= >= 1+ 1- empty? first last sum ok? error-msg assert lines words unlines say`。`ak_vm::vocabulary()` 列出全部的词。

**工具**（宿主提供）：`node`、`clock`、`env@`、`file@`、`file!`、`file-`、`files`（读写挂载的卷）、`stdin@`（读一行标准输入，带行尾换行，输入结束时是空串；见下面“实时输出和标准输入”）、`key@`（读一个按键）、`tty!`（设终端模式：`raw` / `cooked` / `echo` / `noecho`）、`tty@`（终端大小，像 `120x40`）、`sleep`（`( 毫秒 -- )`，任务睡到点为止，放开 CPU、不消耗燃料，CANCEL 马上叫醒，最多一天）、`time`（墙上时间，Unix 秒；内核节点按开机时读的 CMOS 实时时钟加 TSC 走过的时间）、`ms`（节点开机以来的毫秒数，量时间用）、`kv!` `kv@` `kv-` `kvs` `hist+` `hist@`（需 `kv`，记忆在控制面，见下面“Agent 的记忆”）、`ask`（需 `ask`）、`notify`（需 `notify`）、`call`（需 `call`，调用另一个 Agent 服务）、`api`（需 `api`，以 Pod 的 ServiceAccount 身份调用集群 API）、`http`（需 `http`）、`tcp`、`udp`、`chat` / `chat-sys` / `chat-reset`（需 `ask`，多轮对话）、`agent`（需 `ask`，模型驱动、能调 Pod 声明的工具的循环，见“模型与 Agent harness”）。工具出错时是能用 `try` 接住的错误，接不住的才让任务失败（信息还是以前的 `工具: 原因`）。

沙箱：

- **权限在编译期检查**：程序用到未授权的工具直接编译失败；
- 燃料（fuel）计量，每条指令 1，工具调用 10，处理大字符串、大容器、JSON、正则的词按数据量多扣；**燃料耗尽、超出内存上限（OOMKilled）和被控制面取消是 `try` 接不住的**；
- 栈深、调用深度、循环和 `try` 的嵌套、输出大小、字符串长度（默认 64 KiB，以前是 4 KiB；Pod 的 `spec.agent.maxString` 能调到 1 MiB）、列表和映射的元素个数（默认 65536）都有上限，内存上限（`limits.memory`）把栈、命名值、循环里的容器和输出都算进去；
- 正则是 Thompson NFA + Pike VM：不回溯、匹配时不递归，时间是 O(文本 × 模式)，有步数上限；JSON 解析嵌套最多 64 层（内核栈只有 256 KiB）；
- 每 4096 条指令回调一次宿主，节点借此在长任务中继续发心跳、看 CANCEL / STOP（并发模式下锁外跑的任务最多每 10 毫秒才真正拿一次锁看一眼）；节点内核用时钟中断抢占，所以纯计算的循环也不会挡住同一个 CPU 上的别的任务。
- **检查点**：宿主要的话（`Host::wants_checkpoint`），每次工具调用成功以后虚拟机把完整状态（栈、命名值、调用帧、循环、`try`、`[` 的标记、程序计数器、输出、燃料、调用次数）编码成 JSON 交给宿主，`ak_vm::resume` 从这里接着跑；检查点带着程序（连同标准库）的指纹，换了程序的、内容坏了的、超出这次上限的都不认；
- L2 沙箱里 guest 和 L1 之间按 `ak_vm::wire` 的二进制格式传值（整数、字符串、浮点、列表、映射）。

## 5. AI Agent Hook

这是“AI Native”的核心：AI Agent 不只是被调度的负载，还可以**扩展内核本身的行为**。

| Hook 点 | 触发时机 | 初始栈 | 能否拦截 |
|---------|----------|--------|----------|
| `boot` | 节点注册成功后一次 | 节点名 | 否 |
| `task.start` | 任务编译前 | 任务 id, 源码 | 能 |
| `tool.call` | 任务每次调用工具前 | 任务 id, 工具名, 第一个参数 | 能（还能要求人工批准） |
| `tool.result` | 工具调用之后 | 任务 id, 工具名, 结果或错误 | 否 |
| `model.before` | `ask` 把提示词发出去之前 | 任务 id, 提示词 | 能（拒绝时提示词不离开节点） |
| `model.after` | `ask` 拿到回答之后 | 任务 id, 提示词, 回答 | 能（拒绝时回答被扣下） |
| `task.exit` | 任务结束后 | 任务 id, 状态, 输出 | 否 |
| `heartbeat` | 每次心跳 | 运行秒数 | 否 |
| `memory.pressure` | 心跳时节点空闲内存不到四分之一（持续时每分钟一次） | 空闲 MiB, 总 MiB | 否 |
| `admission`（控制面） | Pod 准入（API 和控制器建的 Pod 都过） | 命名空间, 名字, 程序 | 能（拒绝时 API 回 403） |
| `schedule`（控制面） | 调度器对每个候选节点 | Pod 名, 节点名 | 能（否决这个节点；全被否决时 Pod 留在 Pending，原因写着 Hook） |

- Hook 由 AI Agent 通过 `POST /hooks`（或 `akctl hook add`）注册，节点上的点下发给**所有**节点，新加入的节点也会自动收到（类似 DaemonSet）；`admission`、`schedule` 在控制面里编译和执行，不下发。
- **完整的事件**：初始栈和以前一样（老 Hook 照常工作），`event` 词给出整个事件的映射：`point`、`node`、`task`、`namespace`、`pod`，`tool.call` 还有 `tool`、`args`（**全部参数**的列表）、`seq`（这次调用的编号），`tool.result` 有 `ok`、`result`，`model.*` 有 `prompt`、`answer`，控制面的点有 `caps`、`labels`、`nodeLabels`、`priority` 等。
- **身份**：注册时记下认证过的用户（`user`）和自报的 `owner`，`GET /hooks`、`akctl hook ls`、事件、审计记录里都有，也随 `HOOK` 下发到节点。
- **按命名空间**：`POST /hooks?ns=team-a`（`akctl -n team-a hook add`）的 Hook 只看这个命名空间的任务，节点级的点（`boot`、`heartbeat`、`memory.pressure`）不触发；RBAC 按这个命名空间检查，命名空间里的 Role 就能授权注册。
- **签名**：`akd --hook-keys 文件` 给出密钥（`名字 hmac-sha256 十六进制密钥` 或 `名字 ed25519 十六进制公钥`），注册时带 `sig=名字:十六进制签名`，签名覆盖 `ak-hook-v1\n点\n命名空间\nowner\ncaps\n程序`（`governance::signed_message`）。签名不对的直接拒绝；`--require-signed-hooks` 时没签名的也拒绝，所以**下发到节点的 Hook 都是校验过的**。`akctl hook add --sign 名字:密钥` 算 HMAC，`--sign-ed25519 名字:私钥文件` 用 `akctl hook keygen` 生成的 Ed25519 私钥签。
- **判定**：可拦截的点上栈顶为假即拒绝；栈顶是以 `approval` 开头的字符串（比如 `"approval: 写生产库要人看一眼"`）时这次调用要人工批准（见下面）。拒绝和要批准的判定除了 `EVENT`，还作为 `AUDIT` 送回控制面记进审计记录。
- Hook 在内核里同步执行，权限限定在 `kv`、`notify`：Hook 处在拦截路径上，不允许做 `ask` 这种阻塞的网络往返；Hook 的 `kv` 是节点本地的一份草稿（`kv!` `kv@` `kv-` `kvs`），和任务的记忆分开（任务的记忆在控制面，Hook 读不到也写不了）。
- 外部 AI Agent 通过 `GET /events?since=N&wait=秒` 长轮询事件流，看到 Hook 事件、`notify`、`ask`、调度事件、批准请求，再决定下一步（提交任务、调整 Hook、批准）。

### 预算和人工批准

Pod 的 `spec.agent`：

```yaml
spec:
  agent:
    budgets: {ask: 3, http: 20, "*": 100}   # 每种工具最多调用几次（* 是全部加起来）
    approval: [http, api]                   # 这些工具每次调用前都要人工批准（* 是全部）
    approvalTimeoutSeconds: 600             # 等多久没人管就算拒绝
    checkpoint: true                        # 见“检查点”
    maxString: 262144                       # 字符串上限
    memory: {scope: team, shared: [kb], maxKeys: 4096, maxBytes: 4194304}
```

- **预算**在节点上按每次运行计（开了检查点时计数跟着检查点走，重新调度后接着算），用完以后的调用失败（`budget exceeded: 3 ask allowed`，能 `try` 接住），并记一条 `budget` 审计。
- **人工批准**：`spec.agent.approval` 列出的工具，或者 Hook 判定要批准的调用，节点发 `APPROVE`（带工具、全部参数、谁要求的、理由、超时），任务停在这个调用上（照常心跳、处理别的消息，Pod 是 Running）。控制面建一条批准请求（持久化、随高可用复制）并发事件 `approval.requested`。用户用 `POST /approvals/ID/approve` 或 `/deny`（请求体可以写理由）、`akctl approval approve|deny ID --note …`、`kubectl create --raw /approvals/ID/approve -f 文件` 决定（RBAC：`ak.agent` 组 `approvals` 资源的 `update`），决定的人记下来；超时算拒绝（`expired`）。批准了工具照常执行，拒绝了这次调用失败（`not approved: denied by bob: 理由`），程序能接住。同一个任务同一个调用编号只建一条请求（重新调度后重放到这里时用已有的决定）。
- **审计**：Hook 的拒绝和要批准、预算用完、批准的请求和决定（批准、拒绝、超时）、`admission` / `schedule` 的拒绝、Hook 的注册和卸载都记进审计记录（持久化、复制，保留最近 5000 条），`GET /audit?since=N`、`akctl audit` 查看。

### Agent 的记忆

`kv!` `kv@` `kv-`（删）`kvs`（按前缀列出键，是一个列表）以前是每个节点一份内存里的表（最多 1024 个键，节点上所有 Pod 共用，一个 Pod 能读到别的 Pod 的键）。现在记忆在控制面（`memory.rs`），按**作用域**分开：

- 默认每个 Pod 一个作用域 `pod/<命名空间>/<名字>`：别的 Pod 读不到；节点重启、Pod 重新调度到别的节点、控制面重启都还在（随状态持久化，开了高可用时随 Raft 复制，写入在多数副本提交以后才回答节点）；Pod 删掉时一起删掉。
- `spec.agent.memory.scope: 名字`：默认作用域换成这个命名空间里共享的 `ns/<命名空间>/<名字>`；`shared: [名字…]` 列出的共享作用域用 `@名字/键` 访问；没列出的 `@` 访问被拒绝。
- 配额：每个作用域默认 1024 个键、1 MiB（写入的 Pod 的 `maxKeys` / `maxBytes` 能调，最多 16384 个键、16 MiB），超了写入失败。
- **对话历史**：`对话 角色 文本 hist+` 往一段对话末尾加一条消息，`对话 n hist@` 取最近 n 条（0 是全部），是 `{"role","text","ts"}` 的列表；每段最多 1000 条，旧的丢掉。模型 harness 在控制面里直接用 `memory::append` / `memory::history`（和 `pod_scope` / `shared_scope`）读写同一份。
- 查看和管理：`GET /memory`（所有作用域的概要）、`GET /memory?scope=S[&key=K|&conversation=C&n=N]`、`PUT /memory?scope=S&key=K`、`DELETE /memory?scope=S[&key=K]`，`akctl memory ls|get|history|put|rm`；RBAC 是 `ak.agent` 组的 `memory` 资源，按作用域里的命名空间检查。

### 检查点和幂等键

Pod 写了 `spec.agent.checkpoint: true` 时（`runtimeClassName: l2` 和服务型 Pod 除外）：

- 节点在每次工具调用成功以后发 `CKPT`：虚拟机的完整状态（见上面“检查点”）、调用编号、预算计数。控制面每个 Pod 只留最新的一个（持久化、复制），只收当前这次运行发来的，`GET /checkpoints`、`akctl checkpoints` 看概要。太大的（编码前超过 384 KiB）不存，任务照常跑。
- Pod 因为节点掉线、心跳超时等原因重新调度时，`RUN` 带上 `resume=` 检查点、`seq=`、`counts=`，新节点编译同一个程序后从检查点接着跑，不从头来：之前的输出、命名值、循环进度、燃料都接着用。检查点不对（程序换了）时从头跑，并发一个 `checkpoint.discarded` 事件。
- **幂等键**：每次工具调用有一个编号（第几次调用，重放时编号一样）。有副作用的调用（`kv!` `kv-` `hist+` `notify` `call`、非 GET 的 `api` / `http`、`tcp`、`udp`、`file!` `file-`）前节点先发 `BEGIN 编号`，控制面把记录提交以后才回答；做完发 `DONE 编号 结果`。重新调度后重放到一个**已经做完**的编号时，控制面回缓存的结果，节点直接用它，不再调用一遍；**开始了但没报告结果**的（节点在调用中途掉了）回“结果未知”的错误（`outcome unknown: call #4 (http) …`，事件 `call.outcome-unknown`），程序可以用 `try` 接住自己决定，绝不悄悄重做。发往控制面的请求还带着 `idem=编号`。检查点覆盖的编号不会再被问到，从日志里删掉；Pod 跑完或删掉时检查点和日志都删掉。
- 读的工具（`kv@`、`ask`、`file@`、GET 的 `http` 这些）在恢复后会再调用一次（检查点在调用之后，所以只有节点掉线那一刻正在进行的那次）。

典型用法：策略 Agent（拦截危险工具调用）、审计 Agent（记录每个任务结果）、度量 Agent（用 kv 统计工具调用）、编排 Agent（根据 `task.exit` 事件提交后续任务）。示例在 `examples/hooks/`。

**Agent 运行时还没有覆盖的部分**：AgentScript 没有匿名词 / 执行令牌，所以没有高阶的 `map` / `filter` / `reduce`（用 `for … next` 加 `push` 写）；`json>` 没有布尔和 null 类型（读成 1 / 0 和空串，写回去就变了）；正则没有反向引用、环视、命名分组和 Unicode 类；没有 libm，`sqrt` 是牛顿迭代，`pow` 只接受整数指数，没有三角和对数函数；内存上限按值的大小估算，共享的列表每个引用都算一份（偏保守）。检查点只在 L1 直接跑的任务上有（L2 沙箱的虚拟机在 guest 里，状态拿不出来；服务型 Pod 每个请求跑一次，不需要），检查点存在控制面上，每次工具调用之后发一次，体积大的程序（大的列表、长的输出）每次都发整份，没有增量；幂等只保证“做完的不重做、做了一半的报结果未知”，节点直连的 `http` / `tcp` / `udp` 在节点掉线那一刻正在进行的那次，对方可能已经收到，但控制面不知道（报结果未知，由程序决定）；`DONE` 之前、检查点之前控制面换了主副本时，最近一次调用的结果可能没复制出去（同样报结果未知）；缓存的结果是字符串，超过 256 KiB 的不缓存。预算按 Pod 的运行计，没有跨 Pod、按时间窗的配额；人工批准只有一级、一个人批准，没有通知渠道（看事件流、`akctl approval ls`），kubectl 只能经 `--raw` 用，没有 `kubectl get approvals` 资源；Hook 的签名密钥是 akd 启动时读的静态文件，没有轮换和吊销，签名不覆盖注册者身份（身份来自认证）；`schedule` Hook 只能否决节点，不能改打分，否决的输出不进事件流；`memory.pressure` 只看节点的空闲内存，不看单个 Pod 离 `limits.memory` 多远；Hook 的节点本地 kv 不持久化、节点之间不共享；记忆的配额按写入它的 Pod 的设置算，共享作用域没有单独的配额对象。

## 6. 控制面（akd）

和 Kubernetes 的对应关系：

| Kubernetes | agent-kernel |
|------------|--------------|
| kube-apiserver + etcd | `akd` 的 HTTP API + 内存状态（高可用时由 Raft 日志复制，不是 etcd） |
| kube-scheduler | `scheduler.rs`：过滤 + 打分 |
| kubelet | 内核里的 `ak-agent` |
| Pod | Task（一段 AgentScript + 资源/权限约束） |
| node condition / heartbeat | `HB`，15 秒没消息即 NotReady |
| DaemonSet | Hook（下发到所有节点） |
| admission webhook | `task.start` / `tool.call` Hook，但在节点内核里执行 |

调度：

- **过滤**：节点 Ready；有空的任务槽（节点在 HELLO 里报 `slots=`：内核节点默认每个 CPU 一个，老节点和默认的模拟节点一个；服务型 Pod 不占槽）；支持任务所需全部 caps；`require=vmx` 时节点硬件虚拟化已开启；指定了 `node=` 时只能是它；`nodeSelector` 其余键值必须和节点标签完全一致。
- **污点和亲和性**（`placement.rs`）：节点上不被 Pod 的 `tolerations` 容忍的 `NoSchedule` / `NoExecute` 污点挡住调度；`affinity.nodeAffinity.requiredDuringSchedulingIgnoredDuringExecution`（`nodeSelectorTerms` 之间是或，`matchExpressions` 的 In / NotIn / Exists / DoesNotExist / Gt / Lt 和 `matchFields` 的 `metadata.name` 之间是且）必须满足；放不下时按原因分组说明（`1 node(s) had untolerated taint {k: v}`、`node(s) were unschedulable`、`didn't match Pod's node affinity/selector`）。`NoExecute`：已经在节点上跑的不容忍的 Pod 被驱逐（事件 `TaintManagerEviction`），容忍里写了 `tolerationSeconds` 的，污点加上后过了这么久再驱逐。DaemonSet 的 Pod 自动容忍 cordon。
- **Pod 间亲和和拓扑分布**（`topology.rs`）：按 `topologyKey` 的节点标签值分域（`kubernetes.io/hostname` 就是每个节点一个域），只看 Running 的 Pod。必需的 `podAffinity` 要域里已经有选中的 Pod（集群里一个都没有、而 Pod 自己被选中时放行，一组的第一个）；必需的 `podAntiAffinity` 要域里没有，已经在跑的 Pod 的必需反亲和也反过来挡住新 Pod；偏好的按 `weight` 加减分。`namespaces` / `namespaceSelector` 都没写时只看本命名空间。`topologySpreadConstraints` 的 `DoNotSchedule`：放进来后本域的匹配数减各域最小值不能超过 `maxSkew`，节点没有这个标签就不能放，域不到 `minDomains` 个时最小值按 0 算，域只来自满足 nodeSelector / nodeAffinity 的节点；`ScheduleAnyway` 只扣分。`matchLabelKeys`（分布和亲和）按 Pod 自己这些标签的值收窄选择器，`mismatchLabelKeys`（亲和）排除值相同的 Pod；分布的 `nodeAffinityPolicy: Ignore` 时域来自所有节点，`nodeTaintsPolicy: Honor` 时不算不容忍其污点的节点。放不下时的原因和 kube-scheduler 一样（`didn't match pod affinity rules`、`didn't match pod anti-affinity rules`、`didn't satisfy existing pods anti-affinity rules`、`didn't match pod topology spread constraints`）。
- **打分**：`preferredDuringSchedulingIgnoredDuringExecution` 按权重加分，没被容忍的 `PreferNoSchedule` 污点减分；然后空闲内存多者优先，历史分配少者优先（摊开负载）。
- **重排**：节点断线、重新注册或心跳超时，它上面的任务回到 Pending；最多尝试 3 次。

`ask` 工具：任务在内核里调用 `ask`，问题经控制面链路（COM2 或 TCP）送到 `akd`，由 akd 调模型回答（见下面“模型与 Agent harness”）；没有配置时由 `AK_LLM_CMD` 指定的命令回答（stdin 是问题，stdout 是答案，环境变量里有 `AK_NODE`、`AK_TASK`），也没有设这个变量时回一个确定性的模拟答案 `[mock-llm] <问题>`。这样模型接入、密钥都留在控制面，内核里不需要网络栈和 TLS。

### 模型与 Agent harness（`model.rs`、`modelcfg.rs`、`harness.rs`、`mcp.rs`、`eval.rs`）

模型这一侧的 harness 全在 akd 里，节点上只多了几个工具和两种消息。

**提供方**（`model.rs`）：Anthropic Messages API（`POST {baseURL}/v1/messages`，`x-api-key` + `anthropic-version: 2023-06-01`）和 OpenAI 兼容的 Chat Completions（`POST {baseURL}/chat/completions`，`Authorization: Bearer`，所以 vLLM、Ollama、LiteLLM 这类兼容的服务也能接），外加原来的 `AK_LLM_CMD` 命令和模拟模型。HTTP/1.1 自己拼，`https://` 走 rustls（Mozilla 根证书加 `--egress-ca`），响应体支持 Content-Length、chunked 和读到关闭。流式（`stream: true`）按 SSE 一边读一边解析：Anthropic 的 `message_start / content_block_start / content_block_delta（text_delta、input_json_delta）/ message_delta / message_stop / error`，OpenAI 的 `choices[].delta.content`、按 `index` 拼起来的 `delta.tool_calls` 和最后带 `usage` 的那一块（`stream_options.include_usage`）。文本增量写进 Pod 的实时输出（`kubectl logs -f`、attach 能看到；`stdio.rs` 记下其中有多少字节是模型的，Pod 结束后 `logs -f` 接着发程序输出时减掉）。每次尝试有自己的超时（`timeoutSeconds`），429、5xx、408、超时和连接失败按 0.5 s、1 s、2 s…（最多 8 s，加抖动）重试 `retries` 次，服务器给了 `Retry-After` 就按它（最多 30 s）；401、400 这类不重试。每个请求带 `X-AK-Trace-Id`。token 数用提供方回的 `usage`（模拟模型和命令按 4 字节一个估算）。API 密钥只放在请求头里：`Endpoint` 和 `Config` 的 `Debug` 不打印它，错误信息里只有服务器回的 `error.message`。

**配置**（`modelcfg.rs`），没有 CRD，按顺序叠加：
1. 默认：设了 `AK_LLM_CMD` 是 `provider: cmd`（不重试），否则 `provider: mock`；
2. `ak-system/ak-model` ConfigMap（集群默认）；
3. Pod 所在命名空间的 `ak-model` ConfigMap（Pod 注解 `model.ak.dev/config` 可以换成同命名空间的另一个）；命名空间的配置改了 provider 或 baseURL 又没给自己的 `apiKeySecret` 时，不继承集群默认的密钥（免得把它发到别的地址）；
4. Pod 注解 `model.ak.dev/<键>`：`model`、`max-tokens`、`temperature`、`system-prompt`、`stream`、`context-tokens`、`context-strategy`、`max-steps`、`tools`、`words`、`mcp`、`budget-usd`、`budget-tokens`、`log-steps`；不能改 provider、baseURL 和密钥，上限和预算只能往小改；不认识的 `model.ak.dev/` 注解是错误。

ConfigMap 的键：`provider`（anthropic / openai / cmd / mock）、`model`、`baseURL`、`apiKeySecret`（`Secret 名/键`，Secret 和这个 ConfigMap 在同一个命名空间）、`apiKeyEnv`（只在 `ak-system` 里认：从 akd 自己的环境变量取）、`maxTokens`、`temperature`、`systemPrompt`、`timeoutSeconds`、`retries`、`stream`、`contextTokens`、`contextStrategy`（truncate / summarize）、`rateLimitPerMinute`、`priceInputPerMTok`、`priceOutputPerMTok`（每百万 token 的美元价）、`budgetUSD` / `budgetTokens`（每个命名空间）、`podBudgetUSD` / `podBudgetTokens`（每个 Pod）、`maxSteps`、`tools`、`mcpServers`、`logSteps`、`command`。配置在每次请求时解析，改 ConfigMap 马上生效；配置错了（Secret 不存在、键不对、数字不对）请求直接失败，错误信息说明是哪一项。

**记账、预算、限速**（`harness.rs`）：每次模型调用之前查命名空间和 Pod 的累计用量，超过预算就拒绝（`model budget exhausted: namespace X has spent $a of its $b budget` / `pod ns/p has used N of its M tokens`，记一条 `model.budget` 事件）；每个命名空间一个 60 秒的滑动窗口，满了就等，等到这次请求的超时还没有空位就拒绝（`model rate limit: …`）。费用按配置的价格和提供方回的 token 数算。

**新工具**（AgentScript，都要 `caps: [ask]`）：

| 词 | 栈 | 说明 |
|----|----|------|
| `ask` | ( prompt -- answer ) | 一问一答（老接口） |
| `chat` | ( conv message -- reply ) | 多轮对话：历史按（Pod，会话名）存在 akd 里，Pod 重排到别的节点后接着用 |
| `chat-sys` | ( conv system -- ) | 设这个会话的系统提示词（不设就用配置里的） |
| `chat-reset` | ( conv -- ) | 清空会话 |
| `agent` | ( goal -- answer ) | 模型驱动的循环，见下面 |

上下文窗口：每次发之前按约 4 字节一个 token 估算（系统提示词 + 历史），超过 `contextTokens` 时从最早的一轮（用户消息 + 回答）开始丢，最新一条总是留着；`contextStrategy: summarize` 时丢掉的几轮先让模型总结成一段（最多占窗口的三分之一），放进系统提示词（`Summary of the earlier conversation: …`），总结也算用量。Agent 循环里任务（第一条消息）留着，从最早的一步（工具调用 + 结果）开始丢，并在任务后面注明丢过。

**Agent 循环**：程序调 `agent`，节点发 `AGENT task=N goal=…`。akd 按配置（`tools`）和 Pod 的 caps 生成工具定义，发给模型（Anthropic 的 `tools[].input_schema`，OpenAI 的 `tools[].function.parameters`）：
- 内置工具：`kv_get` / `kv_set`（kv）、`notify`、`http_request`（http）、`call_service`（call）、`k8s_api`（api）、`file_read` / `file_write` / `file_delete` / `file_list`、`tcp_send`、`udp_send`、`env_get`、`clock`、`node_name`；`tools` 里可以写组名（`kv`、`file`、`http`、`all`…）或工具名。Pod 没有对应 cap 的工具不发给模型（执行记录里有一条说明）；
- Pod 导出的词：注解 `model.ak.dev/words: "triple(n): 说明; other(a,b): 说明"`，模型看到的名字是 `word_triple`，参数都是字符串；
- MCP 服务器：注解 `model.ak.dev/mcp: "docs=http://mcp:8080/mcp"`（或 ConfigMap 的 `mcpServers`），akd 用 Streamable HTTP 传输（JSON-RPC 2.0 的 POST，回答是 JSON 或 SSE，`Mcp-Session-Id` 会话）做 `initialize`、`notifications/initialized`、`tools/list`（跟着 `nextCursor` 翻页），工具名是 `mcp_<服务器>_<工具>`。连 MCP 服务器按 Pod 的 NetworkPolicy 出站规则检查（不通时这个服务器的工具不发给模型，执行记录里写原因），Pod 要有 `http` cap。

模型回了工具调用时，akd 一个一个地发 `TOOLCALL task=N call=K name=<工具词> n=<个数> a0=… a1=…` 给 Pod 所在的节点，节点在等 `AGENT` 回答的循环里收到后：模型不能调的工具（`ask`、`chat*`、`agent`、`stdin@`、`key@`、`tty!`、`tty@`）拒绝；按任务的 caps 再检查一遍；然后和程序自己调用一样走 `TaskHost::call`，所以 tool.call Hook、NetworkPolicy 的出站白名单、卷的挂载表都照常生效；导出的词从程序源码里只取 `: … ;` 定义（不跑顶层代码）单独编译，参数按顺序压栈，燃料 20 万，输出加栈顶是结果；`mcp:服务器/工具` 只做授权（cap http + tool.call Hook，Hook 看到的工具名是 `mcp`、参数是 `服务器/工具`），真正的请求由 akd 发。结果用 `TOOLRESULT task=N call=K status=ok|err text=…` 回来（每个最多 16 KiB 送回模型）。同一轮的多个调用：节点上的按顺序执行（节点 agent 是单线程的），MCP 调用在节点授权后各开一个线程并行；结果按调用顺序作为 `tool_result` / `tool` 消息送回模型。循环直到模型不再调工具（它的文本就是 `agent` 的结果，最多 3500 字节）、到了 `maxSteps`（报错 `agent stopped after N step(s) without a final answer`）或者预算用完。一个任务同时只能有一个 Agent 循环。等模型的时候 akd 每 30 秒给节点发一个 `KEEPALIVE task=N`，节点的等待时间往后延（ask / chat / agent 默认等 150 秒，收到 KEEPALIVE 或 TOOLCALL 再延 90 秒）。节点重新注册后把同一个请求再发一遍时，akd 认出是同一个（任务、动词、内容的哈希）就只把回答改走新连接，不重新调模型。

**执行记录和指标**：每一步（模型调用、重试、工具调用、MCP 列表、上下文裁剪、预算拒绝、最终答案）记进 Pod 的执行记录：时间、追踪编号（一次 ask / chat / agent 一个，16 位十六进制）、种类、名字、摘要（模型的停止原因、工具调用、文本的开头；工具的参数和结果的开头）、token、费用、耗时、成功与否。每个 Pod 最多 500 步，最多 512 个 Pod（最久没动的让位）。`GET /transcripts`、`GET /transcripts/<ns>/<pod>`（JSON；`?format=text` 是一行一步、适合 `kubectl get --raw` 和 `kubectl logs` 式阅读；`?since=N` 只要后面的），`GET /usage`（每个命名空间和 Pod 的调用次数、错误、token、费用），`GET /metrics`（Prometheus 文本格式：`ak_model_requests_total`、`ak_model_errors_total`、`ak_model_retries_total`、`ak_model_tokens_total`、`ak_model_cost_usd_total`、`ak_model_request_duration_seconds` 直方图、`ak_agent_tool_calls_total`、`ak_agent_runs_total`、`ak_model_budget_refusals_total`、`ak_model_rate_limited_total`、`ak_agent_conversations`，以及 `ak_nodes`、`ak_pods`）。这些接口归在 RBAC 的 `ak.agent` 组（`transcripts`、`usage`、`metrics`），执行记录按命名空间授权。`akctl transcript <pod> [-f] [-o json]`、`akctl transcripts`、`akctl usage`、`akctl metrics`。配置了 `logSteps` / `model.ak.dev/log-steps` 时每次模型调用还往 Pod 的实时输出写一行。ask / chat / agent 和每个模型驱动的工具调用也进事件流（`ask`、`chat`、`agent`、`agent.tool`、`model.budget`）。

**评测**（`eval.rs`，`akctl eval <文件> [-n 命名空间] [--json] [--min-score 0.8] [--keep]`）：评测文件里每个任务是一个 Pod（caps、注解、程序）和若干检查（`expect` 文本、`expect-re` 正则、`expect-tool` / `expect-no-tool` 执行记录里的工具调用、`expect-fail` 失败和错误文本、`timeout`）；akctl 建 Pod、等它结束、取输出和执行记录、打分（全部检查通过才算通过），打印每个任务的结果、步数、token、费用、耗时和总分，`--min-score` 不够时退出码 1。`examples/evals/agent.eval` 的任务写成真模型也能做的样子，`TOOL 名字 {参数}` 行给模拟模型看：模拟模型按这些行调用工具，所以整套评测用 mock 就能跑。

**测试**：`scripts/fake-llm.py` 是本地的假 Anthropic / OpenAI 兼容 / MCP 服务器（按模型名注入 429、超时、503，流式用 chunked 的 SSE，MCP 的 tools/list 用 SSE 回答），`scripts/agent-harness-test.sh` 用它和两个模拟节点跑一遍（见“验证情况”）。不连真的模型 API。

### Kubernetes 核心子集（Rust 重写）

`akd` 提供与 Kubernetes 同形的 REST API（路径、`apiVersion`/`kind`/`metadata`/`spec`/`status` 结构、`Status` 错误对象、`ownerReferences`），资源模型和控制器在 `crates/ak-controller/src/k8s.rs`，REST 路由在 `k8s_api.rs`，YAML 解析在 `yaml.rs`。

| 资源 | 路径 | 支持的操作 |
|------|------|-----------|
| `v1/Node` | `/api/v1/nodes[/{name}]` | list、get、watch、PATCH/PUT（节点自己注册；带 Ready condition、capacity / allocatable、nodeInfo，以及 `vmx`、`virt`、`l2`、`nested` 标签）。能改的是标签（`kubectl label node`，hostname 不能改）、`spec.taints`（`kubectl taint`）和 `spec.unschedulable`（`kubectl cordon` / `uncordon`，同时带上 `node.kubernetes.io/unschedulable:NoSchedule` 污点，`kubectl get nodes` 显示 `SchedulingDisabled`），节点重连和控制面重启后保留（`placement.rs`）。不能 delete（节点的 agent 在跑就会再注册） |
| `v1/ResourceQuota` | `/api/v1/namespaces/{ns}/resourcequotas[/{name}]` | create（含 `kubectl create quota` 的 protobuf）、list、get、watch、PATCH/PUT、delete。`spec.hard` 支持 `pods`、`requests.cpu`/`cpu`、`requests.memory`/`memory`、`limits.cpu`、`limits.memory`、`requests.storage`、`persistentvolumeclaims`、`services`、`configmaps`、`secrets`、`serviceaccounts` 和 `count/<资源>`；创建对象时检查（API 和控制器建的 Pod 都查，控制器被拒绝时记事件、下一轮重试），超了 403 `exceeded quota`；配额里有 CPU/内存项时没写对应 requests/limits 的 Pod 被拒绝；只算没结束的 Pod；`status.used` 读时现算。`scopes` / `scopeSelector`：带范围的配额只管匹配的 Pod、只能写 Pod 相关的项（`BestEffort` 只能写 `pods`），`BestEffort` / `NotBestEffort` 看 requests / limits，`PriorityClass` 按 `priorityClassName`（In / NotIn / Exists / DoesNotExist）；`Terminating` / `NotTerminating` 看 `activeDeadlineSeconds`，akd 的 Pod 没有这个字段，都算 NotTerminating |
| `scheduling.k8s.io/v1/PriorityClass` | `/apis/scheduling.k8s.io/v1/priorityclasses[/{name}]` | create、list、get、watch、PATCH/PUT（`value` 和 `preemptionPolicy` 不能改）、delete（`priority.rs`）。内置 `system-cluster-critical`、`system-node-critical`，不能删改；用户的 `value` 最大 10 亿；只能有一个 `globalDefault`。Pod 建的时候按 `priorityClassName`（没写时用 globalDefault 的）填 `spec.priority`、`spec.preemptionPolicy`，名字不存在时拒绝。调度器按优先级从高到低、同优先级按创建顺序排队；放不下、而挡着它的只是更低优先级的 Pod（任务槽，或不够用的扩展资源）时删掉这些 Pod（事件 `Preempted`，被抢占的 Pod 若属于控制器会被重建、重新排队），写 `status.nominatedNodeName`，等节点空出来再绑定；`preemptionPolicy: Never` 只排队不抢占。几个节点都能抢占时先选违反 PodDisruptionBudget 最少的；没有优雅终止的等待 |
| `policy/v1/PodDisruptionBudget` | `/apis/policy/v1/namespaces/{ns}/poddisruptionbudgets[/{name}]` | create（含 `kubectl create pdb`）、list、get、watch、PATCH/PUT、delete（`pdb.rs`）。`minAvailable` 或 `maxUnavailable`（整数或百分比，百分比向上取整；两个都写被拒绝，都不写等于 `minAvailable: 1`），`selector` 选同一命名空间里的 Pod。status 里有 `expectedPods`（选中的没结束的 Pod 数；k8s 按控制器的副本数算）、`currentHealthy`（Running 的）、`desiredHealthy`、`disruptionsAllowed` 和 `DisruptionAllowed` 条件。`unhealthyPodEvictionPolicy` 原样保存（akd 的 Pod 一跑起来就就绪，两种写法效果一样）；不做 `status.disruptedPods` |
| `POST /api/v1/namespaces/{ns}/pods/{name}/eviction` | Eviction 子资源 | 按 RBAC 的 create `pods/eviction` 授权；选中 Pod 的 PDB 还允许中断（或 Pod 不健康）时删掉 Pod，事件 `Evicted`；不允许时回 429，`kubectl drain` 会一直重试直到超时；被两个以上的 PDB 选中时回 500（和 k8s 一样）。`kubectl drain` 经发现文档里的 `pods/eviction` 走这条路，不再直接删 Pod |
| `v1/LimitRange` | `/api/v1/namespaces/{ns}/limitranges[/{name}]` | create、list、get、watch、PATCH/PUT、delete。`type: Container` 的 `default` / `defaultRequest` 给没写的 Pod 补上（没有 defaultRequest 时等于 default），`max` / `min` 超出范围拒绝；`type: Pod` 只查范围。没有 `maxLimitRequestRatio` 和 PVC 的 `type: PersistentVolumeClaim` |
| `v1/Namespace` | `/api/v1/namespaces[/{name}]` | create、list、get、watch、PATCH/PUT（标签）、delete（先删掉里面的所有对象：工作负载、Pod、Service、NetworkPolicy、ConfigMap、Secret、PVC、Lease、RBAC、ServiceAccount；`default`、`kube-system`、`kube-public`、`kube-node-lease` 不能删）。往没创建过的命名空间里建对象也可以，命名空间随对象隐式出现（和 Kubernetes 不同，Kubernetes 要求先建命名空间）。删除是同步完成的，没有 Terminating 阶段和 finalizer |
| `v1/Pod` | `/api/v1/namespaces/{ns}/pods[/{name}[/log]]`、`/api/v1/pods` | create、list、get、watch、PATCH/PUT（仅标签，规格不可变）、delete（正在跑的 Pod 由节点马上停下，见下面的 CANCEL）、log、exec |
| `v1/ConfigMap` | `/api/v1/namespaces/{ns}/configmaps[/{name}]` | create、list、get、watch、PATCH/PUT、delete |
| `v1/Secret` | `/api/v1/namespaces/{ns}/secrets[/{name}]` | 同上；`data` 为 base64，支持 `stringData` |
| `batch/v1/Job` | `/apis/batch/v1/namespaces/{ns}/jobs[/{name}]` | create、list、get、watch、PATCH/PUT（`parallelism`、`backoffLimit`、标签；模板不可变）、delete（级联） |
| `apps/v1/Deployment` | `/apis/apps/v1/namespaces/{ns}/deployments[/{name}[/scale\|/rollback]]` | create、list、get、watch、PATCH/PUT（模板变化触发滚动更新）、scale、rollback、delete（级联） |
| `apps/v1/ReplicaSet` | `/apis/apps/v1/namespaces/{ns}/replicasets[/{name}[/scale]]` | Deployment 名下的（每个模板版本一个，`<deployment>-<pod-template-hash>`，只读）：list、get、watch；单独创建的：create、list、get、watch、PATCH/PUT、scale、delete（级联） |
| `apps/v1/DaemonSet` | `/apis/apps/v1/namespaces/{ns}/daemonsets[/{name}]` | create、list、get、watch、PATCH/PUT（模板、`updateStrategy` RollingUpdate / OnDelete、`revisionHistoryLimit`）、delete（级联，连同版本历史）。服务型 Pod 换模板时按 `rollingUpdate.maxUnavailable`（整数或百分比，默认 1；没跑起来的和缺 Pod 的节点算在里面）一批批换；`maxSurge`（整数或百分比）：每个节点先起新 Pod、跑起来再删旧的，同时这样做的节点最多 maxSurge 个（每个 Pod 有自己的 IP，新旧 Pod 在一个节点上用同一个端口不冲突），写了 maxSurge 时不再按 maxUnavailable 先删；`kubectl rollout status / history / undo ds` 能用 |
| `apps/v1/StatefulSet` | `/apis/apps/v1/namespaces/{ns}/statefulsets[/{name}[/scale]]` | create、list、get、watch、PATCH/PUT、scale、delete（级联）。`podManagementPolicy` OrderedReady / Parallel；`updateStrategy` RollingUpdate（含 `partition`：序号小于它的 Pod 留在 currentRevision）/ OnDelete；服务型 Pod 换模板时从最大的序号开始按 `rollingUpdate.maxUnavailable`（默认 1，k8s 里还是 alpha 功能）一批批换，没跑起来的副本算在里面；`persistentVolumeClaimRetentionPolicy`（`whenDeleted` / `whenScaled` 为 Delete 时删掉 PVC）；状态里有 `currentRevision` / `updateRevision` / `updatedReplicas`；`kubectl rollout status / history / undo sts` 能用 |
| `apps/v1/ControllerRevision` | `/apis/apps/v1/namespaces/{ns}/controllerrevisions[/{name}]` | list、get、watch（只读，`revision.rs`）：StatefulSet 和 DaemonSet 每个模板一个版本（`<名字>-<模板哈希>`，`revision` 递增，回到旧模板时旧版本改成最新编号），最多 `revisionHistoryLimit` 个（默认 10）；`data` 是 `{"spec":{"template":{…,"$patch":"replace"}}}`，`kubectl rollout undo` 直接把它 PATCH 回去 |
| `batch/v1/CronJob` | `/apis/batch/v1/namespaces/{ns}/cronjobs[/{name}]` | create、list、get、watch、PATCH/PUT（含 `suspend`）、delete（连同它建的 Job） |
| `v1/ServiceAccount` | `/api/v1/namespaces/{ns}/serviceaccounts[/{name}[/token]]` | create、list、get、watch、PATCH/PUT（标签）、delete；每个命名空间隐含 `default`；`/token` 是 TokenRequest（create） |
| `v1/PersistentVolumeClaim` | `/api/v1/namespaces/{ns}/persistentvolumeclaims[/{name}]` | create、list、get、watch、PATCH/PUT（标签、扩容）、delete（还有 Pod 在用时先 Terminating） |
| `v1/PersistentVolume` | `/api/v1/persistentvolumes[/{name}]` | create（静态卷）、list、get、watch、PATCH/PUT（标签）、delete |
| `storage.k8s.io/v1/StorageClass` | `/apis/storage.k8s.io/v1/storageclasses[/{name}]` | create、list、get、watch、PATCH/PUT（标签）、delete；内置默认类 `standard` |
| `v1/Event` | `/api/v1/namespaces/{ns}/events`、`/api/v1/events` | list、get、watch（只读，由控制面和节点的事件生成：Scheduled、FailedScheduling、Created、Completed/Failed、Killing、Requeued、APICall、ServiceCall、NodeReady/NodeNotReady、CronJob/Job 事件……）。和 k8s 的 EventCorrelator 一样，10 分钟内同一对象、同一来源、内容一样的事件合成一条：`count` 加一，`lastTimestamp` 更新，对象名不变（watch 看到 MODIFIED）。放不下的 Pod 每 10 秒最多发一次 FailedScheduling |
| `events.k8s.io/v1/Event` | `/apis/events.k8s.io/v1/namespaces/{ns}/events`、`/apis/events.k8s.io/v1/events` | list、get、watch（只读，和 v1 Event 是同一批事件，换成新格式：`regarding`、`note`、`reportingController`，重复过的有 `series.count`） |
| `v1/Service` | `/api/v1/namespaces/{ns}/services[/{name}]` | create、list、get、watch、PATCH/PUT、delete；`spec.selector` 按标签选中 Pod 作为端点（服务型 Pod，谁建的都行），没有服务型 Pod 时按请求用选中的 Deployment 的模板起 Pod；`spec.clusterIP` 从 10.96.0.0/16 分配（可指定，`None` 是无头服务，不可修改），`spec.ports`；`type: NodePort` 的端口有 `nodePort`（30000–32767，可指定，不写就分一个空的，apply 时沿用，重复的和范围外的被拒绝，ClusterIP 的 Service 不能写）|
| `coordination.k8s.io/v1/Lease` | `/apis/coordination.k8s.io/v1/namespaces/{ns}/leases[/{name}]` | `kube-node-lease` 里每个节点一个（只读，`renewTime` 是最后一次心跳）；其他命名空间：create、list、get、watch、PATCH/PUT、delete，靠 resourceVersion 做选主 |
| `networking.k8s.io/v1/Ingress`、`IngressClass` | `/apis/networking.k8s.io/v1/namespaces/{ns}/ingresses[/{name}]`、`/apis/networking.k8s.io/v1/ingressclasses` | Ingress：create（含 `kubectl create ingress` 的 protobuf）、list、get、watch、PATCH/PUT、delete；IngressClass 只读，只有内置的 `akd`（见下面“集群网络”） |
| `apiextensions.k8s.io/v1/CustomResourceDefinition` 和自定义资源 | `/apis/apiextensions.k8s.io/v1/customresourcedefinitions[/{name}]`、`/apis/{group}/{version}/[namespaces/{ns}/]{plural}[/{name}[/status\|scale]]` | CRD：create、list、get、watch、PATCH/PUT（group、plural、scope 不能改）、delete（连同所有对象）。自定义资源：create、list、get、watch、PATCH（merge patch、JSON patch 和 server-side apply，和 k8s 一样不接受 strategic merge patch）/PUT、delete，`status` 和 `scale` 子资源（见下面“自定义资源”） |
| `rbac.authorization.k8s.io/v1` | `roles`、`rolebindings`（命名空间）、`clusterroles`、`clusterrolebindings`（集群） | create、list、get、watch、PATCH/PUT、delete |
| `authorization.k8s.io/v1` | `selfsubjectaccessreviews` | create（`akctl auth can-i`） |

通用语义：

- **清单格式**：JSON 或 YAML（块映射/序列、`|` 块文本、行内 `[]`/`{}`、注释、多文档）。
- **标签选择器**：`labelSelector` 支持 `=`、`==`、`!=`、`in`、`notin`、存在 `key`、不存在 `!key`，作用于 list 和 watch。
- **watch**：`?watch=true` 返回分块的 JSON 行事件 `ADDED` / `MODIFIED` / `DELETED`，支持 `timeoutSeconds`、`allowWatchBookmarks`（空闲时发 `BOOKMARK`）、`sendInitialEvents`（kubectl 1.32 起的 WatchList：先发现有对象，再发带 `k8s.io/initial-events-end` 注解的 BOOKMARK）、标签和字段选择器（对象变得不匹配时发 DELETED，变得匹配时发 ADDED）。事件来自变更日志（`rv.rs`）：每次算出某类资源的完整快照时（list、get、写入后、watch 每 250 毫秒）和上一次比较，变了的对象拿新的版本号并记一条变更。带 `resourceVersion=N` 的 watch 从日志里按顺序回放 N 之后的变更，再接着发新的；不带或是 0 时先把现有对象当 ADDED 发一遍。N 早于日志保留的范围（最近 2 万条），或者这类资源那时还没被看过时，回 `410 Expired`，客户端会重新 list，和 k8s 一样。两次快照之间的多次修改合成一条 MODIFIED。请求要表格（`as=Table`）时每个事件的对象是一行 Table，`kubectl get -w` 直接逐行打印。
- **字段选择器**：`metadata.name`、`metadata.namespace`，以及任意点分路径（`spec.nodeName`、`status.phase`、`involvedObject.uid`……），`=`、`==`、`!=`。
- **resourceVersion**：全局单调递增的计数器（从启动时的 Unix 时间 × 2^20 开始，重启后也比以前的大），对象内容变了才变；list 的版本号是当时的计数器。PUT/PATCH 带旧版本号时返回 409 Conflict（乐观并发）。高可用时版本号由主副本分配（跟随者把 API 请求转给主副本）。
- **metadata.uid**：创建时分配的随机 UUID（第 4 版），对象活着时不变（更新、重启、切换主副本），删了重建换新的；`ownerReferences` 带属主的 uid，PUT 带的 uid 和 DELETE 的 `preconditions` 是前提条件（见下面“kubectl 直接对接”）。
- **dryRun=All**：所有写操作（包括子资源、server-side apply、DELETE）在状态的副本上照常校验和准入，回答存进去以后的对象，什么都不改（见下面“kubectl 直接对接”）。
- **merge PATCH**：RFC 7386；PUT 是整对象替换。
- **环境变量注入**：Pod 的 `env`（`value`、`valueFrom.configMapKeyRef/secretKeyRef`）和 `envFrom`（`configMapRef/secretRef`、`prefix`、`optional`）在绑定节点时解析，随 RUN 下发到内核，任务用 `env@` 读取。引用缺失时 Pod 停在 Pending，原因写 `CreateContainerConfigError`。

**Service（Agent 之间互相调用）**：任务用 `"服务名" "请求" call` 调用另一个 Agent（需要 `caps: [call]`）。请求经节点链路送到控制面，控制面按 Service 的选择器找到后端 Deployment，用它的模板起一个一次性 Pod，请求放在 `REQUEST` 环境变量、调用方放在 `CALLER`，这个 Pod 的输出就是响应，经 `ANSWER` 回到调用方。后端 Deployment 可以是 `replicas: 0`（纯按需，类似 serverless）。调用方会占着自己的节点等结果，所以被调用的 Pod 总是落在别的空闲节点上；集群只有一个节点时调用会等到超时（120 秒）。每个 Service 有 ClusterIP，也能按名字用 HTTP 访问（下面“集群网络”）。

**集群网络**（`netsvc.rs`）：

- 集群 DNS（`akd --dns 0.0.0.0:5353`，相当于 CoreDNS，UDP 和同一端口上的 TCP；TCP 每条消息前带两字节长度，一条连接能连着问；UDP 回答超过 512 字节、或超过查询里 EDNS 声明的大小时只回问题段并置 TC 位，客户端改用 TCP；上游的 UDP 回答被截断时改用 TCP 问上游；内核和模拟节点的解析器带 EDNS 1232）：`<svc>.<ns>.svc.cluster.local` 解析成 ClusterIP；无头服务（`clusterIP: None`）解析成选择器选中的、正在运行的 Pod 的 IP；`<pod>.<svc>.<ns>.svc.cluster.local` 解析成那个 Pod 的 IP（StatefulSet 的固定名字）；`kubernetes.default.svc.cluster.local` 是 10.96.0.1；`a-b-c-d.<ns>.pod.cluster.local` 是 a.b.c.d（这个命名空间里有 Pod 用这个地址时，相当于 CoreDNS 的 `pods verified`）。SRV：`_<端口名>._<协议>.<svc>.<ns>.svc.cluster.local` 给出这个命名端口（目标是 Service 的名字；无头服务是每个后端 Pod 的 `<pod>.<svc>.<ns>.svc.cluster.local`），`<svc>.<ns>.svc.cluster.local` 的 SRV 列出所有端口，附加段带目标的 A 记录。PTR：ClusterIP 反查 Service 的名字，Pod IP 反查 `a-b-c-d.<ns>.pod.cluster.local`。AAAA 和其他类型：名字存在时回空的 NOERROR（没有 IPv6）。别的名字转发给上游（`--dns-upstream`，默认取 `/etc/resolv.conf`），结果按记录的 TTL 缓存（最多 5 分钟，没有记录的回答缓存 10 秒）；集群里没有的名字回 NXDOMAIN。`type: ExternalName` 的 Service（`spec.externalName`，不要选择器、没有 ClusterIP）回 CNAME，A 查询还带上目标的地址（目标是集群名字时查集群状态，否则用本机解析器，最多跟 4 层）；节点经控制面解析（RESOLVE）时也跟着走一次。LoadBalancer 会被拒绝。高可用时每个副本都按自己复制到的状态回答。
- NodePort（`nodeport.rs`，`akd --node-ports 127.0.0.1` 或 `0.0.0.0`）：控制面在这个地址上给每个 `type: NodePort` 的 Service 端口开一个监听，Service 增删时跟着开关。节点是宿主机上的虚拟机和模拟进程，宿主机就是集群对外的“节点地址”，所以节点端口开在控制面所在的机器上，不在每个节点自己的网卡上。连上来的流量：端点是按行的端口时，连接一直开着，每收到一行经节点链路交给同一个 Pod（`INVOKE method=LINE`，带同一个连接号），回答马上写回；端点是原始 TCP 的服务型 Pod 时，读到对方关掉写方向或停顿 300 毫秒，整段字节经端点所在节点的链路交给 Pod（`INVOKE method=TCP`，事件 `service.tcp`），输出原样写回后关闭；否则按 HTTP/1.1，和 `services/proxy`、Ingress 一样转给 Service（服务型 Pod，或按请求起 Pod）。`protocol: UDP` 的 Service 端口开 UDP 的节点端口：每个数据报交给一个端点（`INVOKE method=UDP`），输出作为一个数据报回给发送方；同一个节点端口 TCP 和 UDP 可以各用一次。NetworkPolicy 按集群外的流量检查。只有主副本转发。
- ClusterIP（相当于 kube-proxy，只做 HTTP）：Agent 用 `http` 工具访问 `http://greeter/greet` 这样的地址时，控制面按 ClusterIP 和端口（`spec.ports` 里没有的端口是 connection refused）找到 Service，像 `call` 一样用后端 Deployment 的模板起一个一次性 Pod：请求体在 `REQUEST`，方法、路径、完整 URL 在 `REQUEST_METHOD`、`REQUEST_PATH`、`REQUEST_URL`，Pod 的输出就是 200 响应体，Pod 失败是 502。每次请求记一条 `service.http` 事件。示例 `examples/manifests/cluster-net.yaml`。
- `services/<名>[:端口]/proxy/<路径>` 子资源：集群外的客户端走同一条路，比如 `kubectl get --raw /api/v1/namespaces/default/services/greeter/proxy/hello`（RBAC 资源是 `services/proxy`，内置的 `edit` 角色有，`view` 没有），最多等 120 秒。
- 服务型 Pod：Pod 规格里写了 `containers[].ports`（TCP 和 UDP，同一个端口号只能是其中一种）的 Pod 不会马上跑完，而是一直处于 Running，在节点的 Pod IP 上监听这些端口；每来一个 HTTP 请求跑一次程序（请求体在 `REQUEST`，方法、路径、来源 Pod 在 `REQUEST_METHOD`、`REQUEST_PATH`、`REQUEST_SOURCE`），输出是 200 响应体，程序出错是 500。端口名是 `tcp` 或 `tcp-…`（像 Istio 那样按端口名约定协议；Kubernetes 的 containerPort 没有 appProtocol 字段）的端口收原始 TCP：读到对方关掉写方向、或者收到一些字节后停顿 300 毫秒（最多 5 秒、64 KiB），整段字节作为 `REQUEST`（`REQUEST_METHOD` 是 `TCP`），输出原样写回后关闭连接；发给这种端口的 HTTP 请求也只是一段字节。端口名是 `line` 或 `line-…` 的端口是按行的交互式 TCP：连接一直开着（空闲 5 分钟关掉），每收到一行跑一次程序（`REQUEST` 是这一行，不带换行；`REQUEST_METHOD` 是 `LINE`；`REQUEST_CONN` 是连接号，kv 可以按它记住一次会话里的状态），输出补上换行马上写回；对方关掉连接时结束。别的 Agent 连过来时第一行是 `AK-SOURCE …`，节点记下来源不交给程序。`protocol: UDP` 的端口每收到一个数据报跑一次程序（`REQUEST_METHOD` 是 `UDP`），输出作为一个数据报回给发送方（最多 1400 字节）；别的 Agent 发来的数据报同样以 `AK-SOURCE …` 一行开头。控制面转来的一整段字节（ClusterIP 经控制面、NodePort、`tcp` 工具）按行拆开一行一行地跑。kv 记忆在控制面里按 Pod 存（节点重启、Pod 换节点都还在），所以能在请求之间保留状态。Pod 状态里有 `requestsServed` / `requestsFailed` / `requestsDenied`。服务型 Pod 不占节点的任务槽，但只能调度到在 Pod 网络里的节点上（内核节点要接 `--pod-net`，模拟节点在 127.10.0.0/16 自带），否则 Pending：`Unschedulable: … not on the pod network`。节点失联时服务型 Pod 重新调度；连接还在的话控制面先让节点停掉它（`UNSERVE`），同一个 Pod 换了地址重新服务时旧的监听让位，免得两处同时在跑。示例 `examples/manifests/pod-net.yaml`。
- EndpointSlice（discovery.k8s.io/v1，`kubectl get endpointslices`，只读）：每个 Service 一个，名字是 `<Service 名>-ak`，带 `kubernetes.io/service-name` 标签，内容和 Endpoints 一样（`addressType: IPv4`，每个端点 ready/serving）。
- Endpoints（`kubectl get endpoints`，只读）：Service 后端里正在服务的 Pod 的 `Pod IP:targetPort`。发往 ClusterIP 的请求先找端点：调用方和端点在同一个 Pod 网络上时控制面只回端点地址，调用方节点直接连过去（`service.route` 事件写着 `direct over the pod network`）；不在同一个 Pod 网络（比如模拟节点访问内核节点）时控制面把请求转给端点所在的节点（`INVOKE` / `INVOKED`）；没有服务型 Pod 时才按上面的方式按请求起一个 Pod。直接按 Pod IP 访问别的 Pod 网络上的 Pod 也经控制面转发（`HTTP mode=pod`）。`services/proxy` 也优先转给服务型 Pod。
- NetworkPolicy（networking.k8s.io/v1，`netpol.rs`）：`podSelector`、`policyTypes`、`ingress[].from` / `egress[].to`（`podSelector`、`namespaceSelector`（按命名空间的标签，包括自动带的 `kubernetes.io/metadata.name`）、`ipBlock` 的 `cidr` 和 `except`）、`ports`（端口号、`endPort`，协议只有 TCP）。没有策略选中的 Pod 不受限；被某个方向的策略选中后，那个方向只放行规则允许的流量（多条策略取并集）。执行的位置：发往 Service 的请求和 `call` 由控制面检查（集群外的 `services/proxy` 来源算作不在集群里的地址）；Pod 之间直连时，接收方节点按控制面下发的来源白名单检查 `X-AK-Source`（`RUN allow=`，策略变了用 `POLICY` 更新），被拒绝的请求回 403 并记 `networkpolicy.deny` 事件；出站规则算成 `网段:端口` 白名单随 RUN 下发（`egress=`），节点在连接之前检查，控制面代发 `https://` 时按解析出的地址检查。集群 DNS 的查询不受出站规则限制。
- Ingress（networking.k8s.io/v1，`ingress.rs`）：akd 自带 Ingress 控制器，IngressClass 只有内置的 `akd`（默认类）。`akd --ingress ADDR` 开 HTTP 入口，`--ingress-https ADDR` 开 HTTPS 入口（按 SNI 选 `spec.tls[].hosts` 对应的 Secret 证书，`tls.crt` / `tls.key`，换了 Secret 不用重启）。请求按 `Host` 头和路径匹配：精确的 host 优先于 `*.` 通配符（只匹配一级），再优先于不写 host 的规则；`Exact` 整个相等，`Prefix`（和 `ImplementationSpecific`）按 `/` 分段前缀匹配；最长的路径优先，同样长时 `Exact` 优先；多个 Ingress 冲突时老的优先；都不匹配用 `defaultBackend`，没有就是 `404 default backend - 404`。后端端口可以写数字或 Service 端口的名字。转发和 `services/{name}/proxy` 一样（服务型 Pod 经节点链路，没有就起一次性 Pod），NetworkPolicy 把它当集群外的来源。`status.loadBalancer` 是入口地址。`kubectl create ingress`（protobuf 请求体）也能用。和 k8s 的区别：没有 `resource` 后端、注解（rewrite、限流这类）、HTTP 自动跳 HTTPS 和 HTTP/2；只有主副本的入口能转发请求（跟随者回 503）。示例 `examples/manifests/ingress.yaml`。
- 每个 Pod 都能用 `env@` 读到 `POD_NAME` 和 `POD_NAMESPACE`（相当于 downward API）。

**资源请求和限制**（`resources.rs`）：Pod 的 `resources`（写在 `containers[0]` 下，和 k8s 一样，或直接写在 spec 下）支持 `cpu` 和 `memory`。

- `requests` 参与调度：CPU 不能超过节点的核数（每核 1000m），内存要放得进节点当前上报的空闲内存。没有节点放得下时 Pod 保持 Pending，原因和 kube-scheduler 的写法一样：`Unschedulable: 0/2 nodes are available: 2 Insufficient cpu`。
- `ephemeral-storage`（requests / limits）和 `emptyDir.sizeLimit`：Pod 的临时存储就是它的 emptyDir 卷，数据由控制面保管、不在节点磁盘上，所以调度不按它挑节点；`sizeLimit` 限制一个 emptyDir 里文件的总大小，`limits.ephemeral-storage` 限制这个 Pod 所有 emptyDir 加起来的大小，超出时那次写入失败（`no space left on device`；k8s 是驱逐 Pod）。ResourceQuota 的 `requests.ephemeral-storage` / `limits.ephemeral-storage` 按它计数。
- 扩展资源（`example.com/gpu` 这种带域名、不在 kubernetes.io 下的名字）：节点的数量用 `kubectl patch node <名字> --subresource=status` 写进 `status.capacity`（和 k8s 的设备插件上报的位置一样，`allocatable` 跟着变，记在控制面、节点重连和控制面重启后都在）；Pod 只能写整数，必须写在 limits 里，requests 不写或等于 limits（不能超卖）；调度器按节点上正在跑的 Pod 已占的数量算剩余，放不下时是 `N Insufficient example.com/gpu`。节点上没有真正的设备，Agent 只是拿到了这个配额；ResourceQuota 的 `requests.example.com/gpu` 按 Pod 占的数量计数（和 k8s 一样只有 requests. 前缀）。
- `limits.memory` 在节点上强制执行：RUN 带上 `mem=字节数`，AgentScript 虚拟机按栈上的值（整数 16 字节、字符串 24 字节加长度）加上已输出的内容计内存，超过就终止，Pod 失败，容器状态是 `OOMKilled`、退出码 137。L2 沙箱里运行的任务一样受限（上限随任务一起传进 L2）。
- `limits.cpu`：Agent 的计算量用燃料（指令数）计，`limits.cpu` 按每核一百万条指令封顶这次运行的燃料（`10m` 就是一万条），用完就是 `out of fuel`。
- 只写 limits 时 requests 取 limits；`status.qosClass` 按 k8s 的规则算（Guaranteed / Burstable / BestEffort）；节点的 `status.allocatable` 是核数和当前空闲内存。
- 和 k8s 的区别：节点的任务槽数（默认每个 CPU 一个）限制同时跑几个普通 Pod；`requests.cpu` 只用来挑节点、不影响节点上的 CPU 调度（节点按 PriorityClass 和 QoS 分优先级，见上面“中断、多核和调度”）；内存限制管的是 Agent 程序自己的数据，不是整个内核的内存。

**认证与 RBAC**（`auth.rs`）：`akd --token-file` 开启认证，令牌文件每行 `令牌,用户名,组1|组2`，请求带 `Authorization: Bearer`。授权用 k8s 的 RBAC 模型（Role/ClusterRole × RoleBinding/ClusterRoleBinding，规则是 verbs × apiGroups × resources × resourceNames，子资源写 `pods/log`），`system:masters` 组是管理员。开启认证时会创建内置 ClusterRole：`cluster-admin`、`view`、`edit`，以及给外部 AI Agent 用的 `ai-agent`（管理 Hook、提交任务、订阅事件，只读工作负载）。原生接口 `/tasks`、`/hooks`、`/events` 归在 `ak.agent` API 组下，同样受 RBAC 约束。节点加入用引导令牌：`akd --node-token`，内核命令行 `token=...`（控制台日志里打码）。不配令牌文件时 API 不做认证，只适合本机开发。

**客户端证书**（`x509.rs`）：`akd --client-ca FILE`（和 kube-apiserver 的 `--client-ca-file` 一样）时 HTTPS 握手请求客户端证书，rustls 按这个 CA 校验证书链、有效期和 clientAuth 用途；证书 Subject 的 CN 是用户名，每个 O 是一个组，再加 `system:authenticated`，然后照常走 RBAC 和身份伪装。证书可选：不带证书的连接照常用令牌，同时带令牌时以令牌为准；别的 CA 签的证书在握手时就被拒绝。高可用时只有主副本认证书（副本把请求转给主副本时不带客户端证书，这时要用令牌）。

**CertificateSigningRequest**（`certificates.k8s.io/v1`，`certs.rs`）：create（校验请求的自签名，ECDSA P-256 或 RSA + SHA-256；`spec.username` / `groups` 由服务端按发请求的用户填）、list、get、watch、delete，`kubectl get csr` 的列和 k8s 一样。`kubectl certificate approve|deny` 经 `approval` 子资源写 `Approved` / `Denied`（互斥，已有的不能去掉）。签发者 `kubernetes.io/kube-apiserver-client`、akd 同时有 `--client-ca` 和 `--client-ca-key`（PKCS#8 的 EC P-256 或 RSA 私钥）时，批准后马上签发：Subject 和公钥照抄请求，用途 clientAuth，有效期按 `expirationSeconds`（默认一年，往前倒 5 分钟），这张证书直接能登录 akd；请求里有 `client auth` 以外的用途（`digital signature`、`key encipherment` 除外）或没有 `client auth` 时写 `Failed`。别的签发者名字只记录批准结果。不做：对 `signers` 的 `approve` 权限检查、`status` 子资源、kubelet 的签发者。

**自定义资源**（`crd.rs`）：建一个 CustomResourceDefinition 之后，它的组版本马上出现在发现文档（`kubectl api-resources`，带短名和类别）和 OpenAPI v3 里（`kubectl explain` 读它的 schema；PATCH 操作声明了 `fieldValidation`，kubectl 把字段校验交给服务端）。对象写入时按版本的 `openAPIV3Schema` 处理，和 k8s 的结构化 schema 一样：剪掉 schema 里没有的字段（`x-kubernetes-preserve-unknown-fields` 的地方保留；`fieldValidation=Strict` 时不剪，回 `strict decoding error: unknown field`），补上 `default`，校验 `type`、`required`、`enum`、`minimum`/`maximum`、`minLength`/`maxLength`、`minItems`/`maxItems`、`minProperties`/`maxProperties`、`multipleOf`、`nullable`、`x-kubernetes-int-or-string`、`pattern`（`regex.rs`：RE2 的常用语法，字符类、`\d \w \s \b`、分组、`|`、`* + ? {n,m}`、开头的 `(?i)`，回溯实现，带步数上限；不支持命名分组、反向引用和 `\p{…}`）、`format`（`date-time`、`date`、`duration`、`ipv4`、`ipv6`、`cidr`、`hostname`、`email`、`uri`、`uuid`、`mac`、`byte`、`hexcolor`、`int32`；其他格式和 k8s 一样不检查）、`x-kubernetes-list-type: set`（元素不能重复）和 `map`（`x-kubernetes-list-map-keys` 不能重复），报错格式和 k8s 一样（`spec.replicas: Invalid value: …`）。`kubectl get` 的表格按 `additionalPrinterColumns` 出列（JSONPath 支持 `.a.b`、`[0]` 和 `[?(@.type=="Ready")]`，`date` 类型显示年龄），没写时是 AGE。`subresources.status`：主资源的写入不改 `status`，`/status` 只改 `status`；`subresources.scale`：`kubectl scale` 改 `specReplicasPath`。`metadata.generation` 在 spec 变化时加一。`x-kubernetes-validations`（`cel.rs`，CEL 的常用子集）：规则在它所在的 schema 位置求值，`self` 是那里的值；更新时 `oldSelf` 是旧值（转换规则在新建、或者旧对象里没有这个字段时不检查；列表元素里的转换规则不检查）；支持字面量、字段和下标、算术和比较、`in`、`&&` / `||`（和 CEL 一样可交换，一边出错另一边能决定结果时不算错）、`?:`、`size`、`has()`、字符串的 `startsWith` / `endsWith` / `contains` / `matches` / `lowerAscii` / `upperAscii` / `trim` / `indexOf`、类型转换、`isSorted` / `sum` / `min` / `max`、宏 `all` / `exists` / `exists_one` / `map` / `filter`；`message` 和 `fieldPath` 照写，没写 message 时是 `failed rule: …`。不支持 `timestamp` / `duration`、`?.`、`quantity` 这类 Kubernetes 扩展库、`messageExpression`、按 schema 的静态类型检查（类型错误在求值时才报）和代价估算（用步数上限代替）。建 CRD 时检查 schema 本身：规则要能编译，`pattern` 要能编译，`uniqueItems: true` 被拒绝（和 k8s 一样），`list-type: map` 要写键。多个版本都 served 时按同一份数据提供（相当于 `conversion: None`，只换 apiVersion）。删 CRD 会删掉它的所有对象，删命名空间会删掉里面的自定义资源；CRD 和对象都持久化、随高可用复制。RBAC 按路径里的组和资源授权（内置的 view/edit 角色不包括自定义资源，和 k8s 没有聚合规则时一样）。CRD 不能用内置的组（`apps`、`*.k8s.io`、`ak.agent`……）。示例 `examples/manifests/crd.yaml` 和 `crd-object.yaml`。

**ServiceAccount 与 Agent 的 `api` 工具**（`serviceaccount.rs`）：Pod 的 `spec.serviceAccountName`（不写就是 `default`）决定它的身份：用户 `system:serviceaccount:<ns>:<名>`，组 `system:serviceaccounts`、`system:serviceaccounts:<ns>`、`system:authenticated`。RoleBinding / ClusterRoleBinding 的 subject 可以写 `{kind: ServiceAccount, name, namespace}`（RoleBinding 里省略 namespace 时取绑定所在的命名空间）。任务用 `"方法" "路径" "请求体" api` 调用集群 API（需要 `caps: [api]`），比如 `"GET" "/api/v1/namespaces/default/pods/hello" "" api`。请求经节点链路送到控制面，控制面只认真正在这个节点上 Running 的任务，取出它 Pod 的 ServiceAccount，按这个身份做 RBAC 检查后执行，响应体（JSON 文本）经 `ANSWER` 返回；被拒绝时任务以 `HTTP 403: User "system:serviceaccount:…" cannot …` 失败。每次调用记一条 `api` 事件。默认的 `default` 账号没有任何权限，要给 Agent 权限就显式绑定角色。不支持 watch，响应超过 96 KiB 时报错（让 Agent 用选择器缩小范围）。

集群外的程序用 TokenRequest 拿令牌：`POST …/serviceaccounts/{名}/token`（`spec.expirationSeconds`，默认 1 小时，最长 7 天），对应 `akctl create token <名>` 和 `kubectl create token <名>`。令牌是 ES256 签名的 JWT（ring，P-256），和 Kubernetes 的绑定令牌一样带 `iss`、`sub`（`system:serviceaccount:<ns>:<名>`）、`aud`、`exp` 和 `kubernetes.io` 声明（ServiceAccount 的 uid，绑定到 Pod 时还有 Pod 的名字和 uid）；签名密钥第一次用时随机生成并随状态持久化（高可用时随快照复制），所以控制面重启后令牌仍然有效。`spec.audiences`（`kubectl create token --audience`）决定令牌给谁用：只有受众是 API 服务器（`https://kubernetes.default.svc.cluster.local`，不写时的默认值）的令牌能调 API，别的受众的令牌由对方用 TokenReview（`POST /apis/authentication.k8s.io/v1/tokenreviews`，要 `create tokenreviews` 权限）或离线用公钥验证：`/.well-known/openid-configuration` 和 `/openid/v1/jwks` 不需要认证。令牌里绑的是 ServiceAccount 和 Pod 的 `metadata.uid`，ServiceAccount 删掉（或删了重建）、绑定的 Pod 删掉（或删了重建同名的）后，令牌立即失效。旧版本发的 `aksa_` 令牌在过期前仍然认。

每个 Pod 自动有一个令牌目录 `/var/run/secrets/kubernetes.io/serviceaccount`（`token`：绑定这个 Pod、受众是 API 服务器的 JWT，每次读都新签一个，1 小时有效；`namespace`；akd 带 `--cluster-ca` 时还有 `ca.crt`），程序用 `file@` 读，可以拿去调集群外的服务或者给 kubectl 用。Pod 写 `automountServiceAccountToken: false` 就没有这个目录；显式挂载到同一路径的卷优先。ServiceAccount 上写 `automountServiceAccountToken: false` 时它的 Pod 默认也不挂，Pod 自己写了的以 Pod 为准。和 k8s 的区别：令牌是读的时候现签的，不是 kubelet 定期轮换写到文件里的。

**身份伪装**：`Impersonate-User` / `Impersonate-Group` 请求头（`kubectl --as`、`--as-group`）按 RBAC 的 `impersonate` 动词检查（`users`、`groups`，`--as system:serviceaccount:<ns>:<名>` 检查 `serviceaccounts`），伪装后的身份自动加上 `system:authenticated`，之后的授权完全按伪装后的身份。`kubectl auth whoami` 走 `selfsubjectreviews`。没有做 `Impersonate-Uid` 和 `Impersonate-Extra-*`。

**`kubectl exec`**：WebSocket 子协议 `v5.channel.k8s.io` / `v4.channel.k8s.io`（kubectl 1.30 起默认用这个；SPDY 没有做），按 `create pods/exec` 授权（`edit` 角色有）。Pod 是一段 AgentScript 而不是容器里的进程，所以 exec 的命令也是一段 AgentScript（`kubectl exec web -- '"GREETING" env@ emit'`）：控制面在目标 Pod 所在的节点上起一个短命的伴随 Pod，用同样的 ServiceAccount、环境变量、能力和卷（节点本地卷、PVC、ConfigMap/Secret 和 kv 记忆都看得到同一份），输出边跑边走 stdout 通道（见下面“实时输出和标准输入”），失败原因走 stderr 通道，状态通道报告退出码（失败是 1），跑完删掉伴随 Pod。`-i` 时：命令里用了 `stdin@` 就是交互式的，客户端的 stdin 一行一行地交给命令，每一行马上能有回答（REPL：`kubectl exec -i web -- '"> " emit begin stdin@ dup len 0 = if drop 1 else emit 0 then until'`）；没用 `stdin@` 时照旧把 stdin 读完作为 `STDIN` 环境变量给命令。`-t` 时是一个真正的终端（`pty.rs`，像内核的 tty 行规则加上 readline）：普通模式下回显、方向键和 Home/End 在行里移动、退格和 Delete、Ctrl-A/E/B/F/U/K/W、Ctrl-L 清屏、上下键和 Ctrl-P/N 翻历史、Tab 补全、中文这类宽字符按两格算、回车把这一行交给命令、空行上 Ctrl-D 结束输入、Ctrl-C 停下命令（退出码 130）；程序用 `tty!` 切到原始模式后按键原样逐个交给它（不回显，Ctrl-C 也是一个按键），`noecho` 时输入不回显（读密码），`key@` 等按键时这一次按原始模式交过去；输出的 `\n` 写成 `\r\n`（原始模式下原样）；resize 通道（通道 4）报上来的终端大小程序用 `tty@` 读，窗口改了马上跟着变。`-t` 时 stdin 总是交互的。

**终端里的 shell**（`shell.rs`、语法在 `shparse.rs`）：`kubectl exec -it POD -- sh`（`bash`、`ash`、`zsh`、`dash`、`aksh` 也一样）打开一个能交互的 shell。Pod 里没有 /bin/sh，所以 shell 在控制面上，每个会话一个：带颜色的提示符（Pod 名、当前目录，`$?` 不是 0 时变红），终端的行编辑、历史和 Tab 补全（内置命令和 AgentScript 的工具名）。一行按 sh 的样子拆开：`;`、`&&`、`||`、`!`，`$?` 是上一条的退出码；管道 `a | b | c`；变量 `X=1`、`$X`、`${X}`、`$!`，`export`、`unset`、`env`（export 的变量）、`set`（全部），双引号里展开、单引号里不展开，反斜杠转义；`X=1 cmd` 只给这一条命令；重定向 `<`、`>`、`>>`（`/dev/null` 也行）；`#` 注释。内置命令：`ls`（根目录下列出卷的挂载点）、`cat`、`echo [-n]`、`rm`、`cd [目录|-]`、`pwd`、`grep [-vicnqF]`（用 `regex.rs` 的正则）、`wc`、`head`、`tail`、`sort [-rnu]`、`uniq [-c]`、`tee [-a]`、`true`、`false`、`sleep`、`jobs`、`fg`、`bg`、`kill`、`wait`、`hostname`、`whoami`、`uname`、`history`、`clear`、`help`、`exit [退出码]`。读写文件的命令和重定向直接读写控制面上的卷（emptyDir、PVC、ConfigMap、Secret，和节点上的程序看到同一份），卷在节点本地磁盘上（hostPath、local PV）时翻译成 `files` / `file@` / `file!` / `file-` 到节点上做。哪条命令按 shell 切、哪条是 AgentScript 看第一个词（跳过开头的赋值）：是内置命令就是 shell 命令，否则这一段原样是 AgentScript（字符串、`( … )` 和 `\ ` 注释原样，`<` `>` 是比较词不是重定向，定义 `: 名字 … ;` 里的 `;` 是 AgentScript 的），只有 `|` `||` `&&` `&` 和定义外面的 `;` 分开命令，`$X` 展开（字符串里按字符串转义插进去），`'…'` 变成一个不展开的字符串。AgentScript 命令和 exec 一样起伴随 Pod 跑，export 过的变量加进它的环境变量（`env@` 读到，unset 掉的 Pod 变量读到空串）；在前台、标准输入是终端时输出实时写到终端，终端的输入交给它的 `stdin@` / `key@`；命令跑着时提前敲的行、命令没读走的留给 shell 当下一条命令（和真终端一样）。管道：节点一次只跑一个程序，所以管道的各段**依次**跑，前一段的全部输出是后一段的标准输入（AgentScript 用 `stdin@` 一行一行地读、读完是空串，不超过 4 KiB 时也放在 `STDIN` 环境变量里，和 `exec -i` 一样）；多段的管道和后台作业像子 shell，里面的 `cd`、赋值、`export` 不改会话。作业控制：每条与或链是一个作业；`cmd &` 在后台跑，报 `[1] 1001`（作业号和一个会话里的“进程号”）；`jobs [-lp]`、`fg [%n]`、`bg [%n]`、`kill [-SIG] %n|进程号`（TERM、KILL、INT、HUP、STOP、CONT）、`wait [%n…]`，`%%`、`%+`、`%-`、`%命令开头` 都认；Ctrl-Z 挂起前台作业（控制面给节点发 `STOP`，`fg` / `bg` 发 `CONT`，`sleep` 记下还剩多久），`;` 后面的命令接着跑，`$?` 是 148；Ctrl-C 只停前台作业，这一行剩下的不跑，`$?` 是 130；后台作业的输出按整行插在正在编辑的行上方（擦掉这一行、写输出、再画回提示符和已经敲的字，`pty.rs` 的 `print_above`）；后台作业要读终端时停下（`Stopped (tty input)`），`fg` 之后才把输入交给它；后台作业结束、被 kill、停下时在下一个提示符之前报告（`[1]+  Done                    sleep 3`，格式和 bash 一样）；有挂起的或在跑的作业时第一次 `exit` / Ctrl-D 只警告（`There are stopped jobs.`），再来一次才退出，退出时作业的伴随 Pod 都删掉。前台的 AgentScript 命令因为节点被后台作业占着而等了两秒以上时，提示是哪个作业占着。不带 `-t`、stdin 是管道时（`kubectl exec -i POD -- sh < script`）每一行是一条命令，没有提示符、回显和作业通知，输入读完后等后台作业跑完，`exit N` 或最后一条命令的 `$?` 决定退出码。空闲 30 分钟（没有在跑的作业时）自动退出。客户端断开、按 Ctrl-C 或超过 5 分钟时伴随 Pod 被删掉，节点上的程序收到 CANCEL 停下。只能对 Running 的 Pod（服务型 Pod 和正在跑的 Pod）exec。伴随 Pod 和目标 Pod 共用 emptyDir（和同一个 Pod 里的容器一样）。

**`kubectl attach`**（`exec.rs`）：同样的 WebSocket 子协议，按 RBAC 的 create `pods/attach` 授权。控制面让节点实时送这个 Pod 的输出（`STREAM`），Pod 开始跑以来的输出先送一遍，之后来一段送一段；Pod 跑完时失败原因发到 stderr 通道，状态通道报告退出情况（kubectl 的退出码跟着变）；服务型 Pod 不会结束，连接保持到客户端断开。`-i` 时客户端的输入交给 Pod 的 `stdin@`（Pod 规格要写 `containers[].stdin: true`，否则输入被丢掉），`-t` 和 exec 一样是真正的终端（Ctrl-C 不停 Pod，因为 attach 不拥有它）。客户端断开不影响 Pod，可以再 attach 上去。已经结束的 Pod 回 400 `cannot attach a container in a completed pod`。

**实时输出和标准输入**（`stdio.rs`）：节点上的 agent 在程序每次调工具之前和每 4096 条指令时把新的输出发给控制面（`OUT task=N text=…`），但只对要求了的任务这样做：RUN 带 `stream=1`（exec 的伴随 Pod、写了 `stdin: true` 的 Pod），或者跑着的时候控制面发 `STREAM task=N`（有人 attach 或 `kubectl logs -f`）；后者的第一次发送把到目前为止的输出全补上，所以实时输出总是最后完整输出的前缀。`kubectl logs -f`（`?follow=true`）用分块传输把输出来一段送一段，Pod 结束时结束；Pod 还在 Pending 时等它开始。程序调 `stdin@` 时节点发 `READ task=N`，控制面手上有一整行（或者输入已经结束）就回 `ANSWER`，否则等 exec / attach 的客户端送来（最多等一小时）；没写 `stdin: true`、也不是交互式 exec 的 Pod 马上读到结束。模拟节点和内核节点（串口链路和 TCP 链路都一样）都支持；`runtimeClassName: l2` 的 Pod 能用 `stdin@`（工具调用经 hypercall 回到 L1），但输出要等 L2 里的程序跑完才一次交回。

**`kubectl cp`**：kubectl cp 是用 exec 跑 `tar`，控制面认出这条命令，直接在目标 Pod 的卷上打包（`tar cf -`，拷出来）或解包（`tar xf - -C 目录`，拷进去），不起伴随 Pod。卷是 ConfigMap / Secret（只读）、emptyDir 和 PVC 都可以；节点本地的卷（hostPath、local PV）不在控制面上，拷不了；只能拷文本文件（Agent 的文件工具读写的是文本）。

和 k8s 的区别：命令看不到原程序内存里的状态，没有 TTY（`-t` 忽略），没有交互式会话（stdin 先读完再跑），高可用的跟随者副本不转发 exec（kubectl 要连主副本）。

**存储卷**（`storage.rs`）：卷有两种放法。默认的卷数据放在控制面里（随状态持久化到 `state.json`），相当于一个由控制面提供的网络存储，CSI 驱动名 `ak.agent/akd`，所以 Pod 换到哪个节点、控制面重启，数据都还在。接了磁盘的节点上还可以用节点本地的卷（`hostPath`、`local` PV、`local-path` 存储类），数据在节点自己的磁盘上，见下面“节点本地磁盘”。

- StorageClass：内置默认类 `standard`（`provisioner: ak.agent/akd`，`reclaimPolicy: Delete`，`volumeBindingMode: Immediate`），也可以建别的类（`Retain` 回收策略）。
- PVC 没有 `volumeName` 时先找同类、容量够、访问模式兼容的空闲静态 PV，找不到就按存储类动态建一个 `pvc-<命名空间>-<序号>`（PVC 的创建序号）并绑定；写 `volumeName` 时只绑那一个。单个卷最大 1 GiB。扩容：把 `requests.storage` 改大，PV 跟着变大；不能缩小。
- 删除 PVC：还有没结束的 Pod 在用时先标为 Terminating（带 `deletionTimestamp`），不用了再删；PV 按回收策略一起删掉（Delete）或保留数据变成 Released（Retain）。
- 访问模式：ReadWriteOnce 的卷在某个节点上被运行中的 Pod 用着时，别的 Pod 只能调度到那个节点；ReadWriteOncePod 只能被一个运行中的 Pod 使用；PVC 还没绑定、正在删除时 Pod 保持 Pending（原因写在 `status.reason`）。
- Pod 的卷：`volumes` 支持 `persistentVolumeClaim`（可 `readOnly`）、`emptyDir`（跟着 Pod，Pod 删除时清掉）、`configMap`、`secret`（只读，键就是文件名）；`volumeMounts` 写在 `containers[0]` 下（和 k8s 一样）或直接写在 spec 下。
- **节点本地磁盘**：内核有 virtio-blk 驱动（`virtio_blk.rs`，legacy 接口；请求完成时来 MSI-X 中断，等的线程睡着不占 CPU，没有中断时轮询；支持刷盘），开机挂上磁盘上的 akfs v2（目录、属主和权限、元数据日志 + 数据写时复制，v1 的盘自动迁移，见 3 节“文件系统（akfs v2）和 VFS”）；`scripts/run-node.sh` 设 `AK_DISK=磁盘镜像`（没有就建一个 `AK_DISK_SIZE`，默认 64M）。模拟节点用 `--disk 目录`（宿主上的目录）。有磁盘的节点在 HELLO 里报告 `disk=MiB`，Node 的 `status.capacity` 有 `ephemeral-storage`。
  - `hostPath`（`type` 只认空、`Directory`、`DirectoryOrCreate`）：节点磁盘上的一个目录，同一个节点上的 Pod 共用，节点重启后还在。用了它的 Pod 只调度到有磁盘的节点（都没有时 `Unschedulable: … have no local disk`）。
  - `local` PV：`spec.local.path` 加上 `spec.nodeAffinity.required`（`kubernetes.io/hostname In [节点]`，必须写），用它的 Pod 只能去那个节点。
  - 内置存储类 `local-path`（`provisioner: ak.agent/local-path`，`volumeBindingMode: WaitForFirstConsumer`，相当于 rancher 的 local-path-provisioner）：PVC 先保持 Pending，第一个用它的 Pod 被调度器放到某个有磁盘的节点上时，在那个节点的磁盘上建卷（`/local-path/<PV 名>`），PVC 带上 `volume.kubernetes.io/selected-node` 注解，PV 带上 nodeAffinity。自己建的存储类也可以写 `volumeBindingMode: WaitForFirstConsumer`。
  - 这类卷的文件工具请求由节点自己处理（RUN 带 `local=` 挂载表），不经过控制面；容量按卷里文件的总大小检查。删除 PVC（回收策略 Delete）时控制面让节点清掉磁盘上这个卷的文件（`DISKRM`），节点不在线就等它注册时再发。
- Agent 的文件工具（不需要 caps，只能访问挂载了卷的路径）：`"路径" file@`（读）、`"路径" "内容" file!`（写，检查卷的容量，单个文件最多 96 KiB）、`"路径" file-`（删）、`"目录" files`（列目录，每行一个名字，子目录带 `/`）。请求经节点链路送到控制面（`FILE` 行），按 Pod 的挂载表做最长前缀匹配找到卷；路径里不许 `.` 和 `..`，只读挂载和 configMap/secret 卷写入时报 read-only file system。L2 沙箱里的任务同样能用。

**高可用**（`ha.rs`）：`akd --id N --peers 1=IP:端口,2=IP:端口,3=IP:端口 --ha-token 令牌` 起多个副本（`--peers` 是各副本的 `--api` 地址，包括自己；副本之间 Raft 用的端口默认是 API 端口加 10000，也可以写成 `1=IP:端口@IP:Raft端口`）。之后可以在线增减副本（见下面“成员变更”）。

- 每个 akd 副本里嵌着一个 akv 成员（`ak-kv`，见 6.5 节）：Raft 是 akv 的那一套（PreVote、CheckQuorum、流水线复制、批量写盘、ReadIndex、快照），心跳 100 ms，选举超时 1–2 秒随机。副本之间是 akv 的二进制连接，每条连接先发 `--ha-token` 做认证（固定时间比较），对不上就断开。
- 存储的布局和 kube-apiserver 存进 etcd 的做法一样，一个对象一个键：`/ak/e/<字段>/<对象>` 是列表字段（Pod、Job、ConfigMap、Secret……）里的一个对象，键是 `#<id>`、`<命名空间>/<名字>`、`n:<名字>`，注解和 managedFields 是 `o:<kind>/<命名空间>/<名字>`；`/ak/f/<字段>` 是其他顶层字段的值（列表字段在这里只记对象的顺序），`/ak/fields` 是顶层字段的顺序。拼起来和 `state.json` 是同一格式。字段和对象的序列化、恢复都在 `persist.rs` 的字段表 `FIELDS` 里，`state.json` 也是按它写的。
- 日志里记的是操作，改动是改的时候记下的：状态里要复制的集合（Pod、ConfigMap、Deployment……32 个）都是 `track::Tracked` 表，读起来就是 `BTreeMap`，但没有 `DerefMut`，改对象只能用它的 `insert`、`remove`、`get_mut`、`entry`、`retain`、`values_mut` 这些方法，表就记下可能改了的键（API 写请求、控制器、调度器、节点上报都一样，漏记过不了编译）。提交时主副本只把记下的对象序列化，和上次提交出去的文本比较：变了的写成 Put、没了的写成 Delete，有对象加进来或删掉时再写一次这个字段的顺序；计数器、密钥、`pod_index` 这些小字段每次整段比较。不再每次把整份状态序列化、解析、比较。`get_mut` 拿了没改也算记下，多比较一个对象而已；一下碰到所有对象的方法（`values_mut`、`clear`）和记得太多（没开高可用时没人来取）记成整个字段，提交时只比较这一个字段。一次请求的改动放进一个 akv 事务，也就是一条 Raft 日志；控制器和调度器的改动每 200 ms 提交一次。每个事务带一个比较：`/akha/leader` 的值还是这个主副本上任时写的“编号:任期”，所以退位的旧主副本迟到的事务会失败，不会盖掉新主副本的状态。有事务失败时，等之前的事务都有结果，再和 akv 里的内容整个比较一次，把可能丢掉的改动重新写一遍；刚接手时也整个比较一次（恢复时会规整一些字段）。
- 应用：每个副本（包括主副本）watch akv 的整个键空间，按修订号顺序把提交的改动应用到“已提交的状态”上。跟随者的内存状态只改动提交过来的对象（`FIELDS` 里每个字段的 `put` / `del`，和整个恢复用的是同一份代码），启动后第一次、修订号接不上（装了主副本发来的快照）或者遇到不认识的键布局时才整个重建。跟随者的内存状态总是已提交的状态。主副本的内存状态可以跑在已提交的状态前面，退位时丢掉没提交的部分，回到已提交的状态。
- 交叉检查：`AKD_HA_CHECK=1`（单元测试里总是开着，`scripts/ha-test.sh` 也开着）时，主副本每次提交后把记下的改动拼成的状态和整个状态的快照比较，跟随者每次应用后把内存状态和按已提交的状态整个恢复的结果比较；对不上就记在 `/ha/status` 的 `check` 里并整个重新同步。单元测试里还有一个随机改动状态（API 的增删改、控制器、节点上报、自定义资源、Hook）的测试，每一步都比较增量的操作和整个比较前后两版状态（`ha::ops`）的结果。
- 开销（`cargo test --release -p ak-controller -- --ignored bench_replicate`，1000 个 ConfigMap 加 200 个 Pod，状态约 300 KB）：改一个 Pod 后提交一次，主副本在状态锁里花的时间从约 5 ms 降到 30–80 µs；什么都没改的心跳提交从 1.8 ms 降到 4–9 µs；跟随者应用一次改动从 6–7 ms 降到 30–75 µs（几次运行的范围，机器上同时跑着别的测试时偏高）。
- 当选：akv 选出主副本后，akd 先写一次 `/akha/leader`。这一条提交时之前任期的日志也都提交并应用了，akd 再从已提交的状态接手，开始调度、跑控制器、接受节点连接。
- 落盘：`--data-dir` 下的 `kv/`，akv 的 WAL（每条记录带长度和 CRC32C，追加后 fsync，写到一半的尾巴启动时截掉）和快照。每应用 100 条日志存一次快照并压缩日志，MVCC 只留最近 1000 个修订号的历史。重启时从快照加 WAL 恢复，`state.json` 只是普通的持久化副本，删掉也能从日志恢复。落后太多的副本收主副本的快照。
- 先提交再确认、再动作：API 的写请求（包括转发来的、Agent 用 `api` 工具做的）要等包含这次改动的事务被多数副本写盘并提交（最多 2 秒）才回复；2 秒内没提交时回 503（`not committed by a majority`），这时写入可能生效也可能不生效，和 etcd 超时一样。调度器把 Pod 绑到节点后，等绑定提交了才给节点发 `RUN`，所以节点不会去跑一个切换后不存在的绑定。
- 读：主副本用 ReadIndex 向多数副本确认自己还是主副本后才回答 GET，确认不了回 503。跟随者把读请求也转给主副本。
- `/ha/status` 有 `term`、`commitIndex`、`lastApplied`、`lastIndex`、`snapshotIndex`、`revision`、`keys`、`leader`、`replicas`（投票成员数）、`learners`；`replication` 里有提交了多少个事务、多少个操作、多少字节，发出和装上了多少份快照；`timing` 里有主副本生成事务、跟随者应用改动的平均时间；开着交叉检查时有 `check`。
- 成员变更（用 akv 的成员变更，和 etcd 的 member add / promote / remove 一样，一次改一个）：管理员（RBAC 里 `*` 组 `*` 资源的权限，比如 `system:masters`、cluster-admin）用 `akctl ha add <编号> <API地址> [Raft地址]`（`POST /ha/members`，跟随者转给主副本）把新副本加成 learner，回答里有新副本启动时用的 `--peers`（现在的成员加上它自己）；新副本用 `akd --id N --join --peers … --api …` 启动，learner 从主副本收日志或快照，不投票、不算多数；主副本看到它确认复制到的位置离提交的位置不到 20 条时自动把它升为投票成员。`akctl ha remove <编号>`（`DELETE /ha/members/<编号>`）删掉一个副本，可以是主副本自己：删除提交以后它退位（`/ha/status` 的 `role` 是 `removed`），剩下的副本一个选举超时内选出新的主副本；不能删掉最后一个投票成员。`akctl ha members`（`GET /ha/members`）列出成员、角色和复制到的位置。成员表在 akv 的日志和快照里，重启的副本按日志里的成员变更恢复（`--peers` 只在第一次启动时用）。跟随者转发请求时按 akv 成员表找主副本的 API 地址，所以新加的副本也能当主副本被找到。
- 新副本的地址怎么到客户端和节点：不会自动到。`akctl`/kubectl 的地址列表、节点的 `--server` 和内核命令行的 `cp=` 都是启动时给的。客户端问到列表里任何一个还在的成员都行（跟随者转发给主副本），删掉的副本回 503（没有主副本）后 `akctl` 换下一个地址。节点只连主副本的 `--nodes` 地址（跟随者拒绝节点连接）：新副本当了主副本、而节点的列表里没有它时，节点连不上，要等主副本换回列表里的副本，或者用新的列表重启节点。
- 主副本一个选举周期联系不上多数副本时自己退位（CheckQuorum）；只剩少数副本时没有主副本，API 返回 503，不接受写入。被隔离的副本回来时 PreVote 让它不抬任期、不打断主副本。
- 只有主副本跑调度器和控制器、接受节点连接。跟随者把收到的 API 请求（包括 watch 和 HTTPS 进来的 kubectl 请求）原样转发给主副本，认证和授权由主副本做。节点连到跟随者时被拒绝（`REJECT reason=not-leader`），主副本退位时也会断开节点。
- 客户端和节点可以给多个地址（节点连到跟随者时收到 `REJECT` 后对方关掉连接，节点马上换下一个地址）：`akctl --server a,b,c`（或 `AK_SERVER`），`ak-node-sim --server a,b,c`，内核命令行 `cp=IP:端口,IP:端口,…`（`AK_NET=1 scripts/run-node.sh 名字 a,b,c`）；连不上或被拒绝就换下一个。串口链路只能接一个地址，没法切换。
- 写前复制：调度器把 Pod 绑到节点后，先等这个绑定复制到多数副本，再给节点发 `RUN`。主副本在这之前挂了，节点根本没收到 `RUN`；之后挂了，新主副本也知道 Pod 绑在哪个节点上。
- 切换后接手正在跑的 Pod（Pod 不重跑）：恢复出来的 Running Pod 保持 Running，等节点重新注册。节点的 `HELLO` 报告手上的任务：`busy=` 是正在跑的（任务等回答或等网络时控制面换了，节点当场重新注册，再把请求发一遍），`serving=` 是服务型 Pod，`finished=` 是最近跑完、结果会在 `WELCOME` 之后重发的。报告了的 Pod 接着用（`pod.adopted` 事件），没报告的重排，节点报告了但控制面不认的服务型 Pod 让节点停掉。20 秒内节点没回来的 Pod 才重排。`RUN` 带 `run=第几次运行`，`RESULT` 原样带回，重排过的 Pod 收到旧一次运行的结果时不算。节点断线后同样等 10 秒再重排，重连回来的节点上的 Pod 不重跑。控制面单副本重启（`--data-dir`）也走这条路。
- 还没做的部分：记下的是“哪个对象可能改了”，提交时还是把这些对象整个序列化再比较（不是字段级的补丁），一个 CRD 的所有自定义对象、一个对象的模板历史各是一个键，改一个就写整组；有对象加进来或删掉时整个字段的顺序重写一次（1000 个对象约 20 KB）；`--data-dir` 的 `state.json` 还是每秒把整份状态序列化一次比较（高可用时它只是普通副本）；主副本内存里和 watch 里能看到还没提交的改动（控制器每一轮的改动最多 200 ms 后才进日志，主副本这时挂了会丢，新主副本会重新算出来）；节点上的动作只有 `RUN` 等提交，`CANCEL`、调用和节点上报不等；成员变更一次一个（没有联合共识），learner 升级的条件是固定的 20 条；新副本的地址不会自动告诉节点和客户端（见上面）；被删掉的跟随者不一定知道自己被删了（日志没发到它那里时它还以为自己是成员，要手动停掉）；只有一个 Raft 组；emptyDir 卷和事件流不复制；akd 的副本不对外提供 etcd 的 API。

**持久化**（`persist.rs`）：`akd --data-dir DIR` 时，状态每秒检查一次，有变化就原子地写入 `DIR/state.json`（权限 0600），启动时读回。保存 Pod、Job、Deployment（含 revision 和上一个模板）、DaemonSet、StatefulSet（含每个序号固定的节点）、CronJob（含上次运行时间）、ConfigMap、Secret、Service、ServiceAccount 和令牌签名密钥、StorageClass、PV（含卷里的文件）、PVC、RBAC 对象、Hook 和计数器（emptyDir 不保存）；不保存节点（内核节点会自动重连注册：控制面在新连接上发 `RESYNC`，节点重新 `HELLO`）、事件流和进行中的调用。重启时处于 Running 的 Pod 先保持 Running，节点重新注册时报告它还在跑就接着用，没报告或 20 秒内节点没回来才重排（见上面“高可用”）。

控制器循环（`k8s::reconcile`，与调度器同一个 100ms 周期）：

- **Job 控制器**：按 `parallelism` 创建 Pod，直到 `completions` 个成功；失败数超过 `backoffLimit` 即 Failed。
- **Deployment 控制器**：保持 `replicas` 个活跃 Pod。Agent Pod 是“跑完一轮就退出”的，所以控制器在 Pod 结束后立刻补一个新的，副本就成了持续运行的 Agent 循环。每个 Pod 带 `pod-template-hash` 和 `deployment.kubernetes.io/revision` 标签。**滚动更新**：模板变化时 revision 加一，旧模板里还没开始的 Pod 立即替换，正在跑的跑完即退出，新 Pod 全部用新模板。服务型 Pod（写了 ports、一直 Running）按 `spec.strategy` 替换：`RollingUpdate` 的 `maxSurge`（默认 25%，向上取整）和 `maxUnavailable`（默认 25%，向下取整，两个都是 0 时当 1）决定新旧加起来最多几个、至少几个可用，旧 Pod 一批批删掉（每个 Pod 有自己的 IP，新旧 Pod 能在同一个节点上用同一个端口）；`Recreate` 先删掉所有旧 Pod 再建新的。`metadata.generation` / `status.observedGeneration`、`availableReplicas` 和 `Available` / `Progressing` 条件照 Kubernetes 的写法，`kubectl rollout status` 能等到滚动完成；`status.rolloutComplete` 表示所有活跃副本都是新模板而且可用。`spec.paused`（`kubectl rollout pause` / `resume`）：暂停期间改的模板先记下，`spec.template` 显示新模板但不滚动，恢复时再滚动。`spec.minReadySeconds`：服务型 Pod 跑够这么久才算可用（滚动时按它决定能不能再删旧的）；`spec.progressDeadlineSeconds`（默认 600）：revision、新 Pod 数和可用数这么久都没变就把 `Progressing` 置为 False、原因 `ProgressDeadlineExceeded`，`kubectl rollout status` 会报错退出。`/rollback` 切回上一个模板。每个 Deployment 只保留最近 5 个已结束 Pod，更早的回收并计入 `completedRuns`/`failedRuns`。
- **DaemonSet 控制器**（`workloads.rs`）：每个 Ready、且满足模板约束（caps、nodeSelector、runtimeClassName……）的节点上始终有一个活跃 Pod，钉在该节点上；节点掉线或不再符合时，它上面还没开始的 Pod 删掉；模板变化时没开始的旧 Pod 替换成新模板。
- **StatefulSet 控制器**：`replicas` 个有固定名字的 Pod（`<名>-0`、`<名>-1`……），按序号依次创建（OrderedReady：前一个跑起来或跑完过一次才建下一个），缩容从最大序号开始。每个序号第一次落到某个节点后就钉在那里，所以它的 `kv` 记忆一直跟着它；固定节点掉线时暂时解除。`volumeClaimTemplates` 给每个序号建一份自己的 PVC（`<模板名>-<名>-<序号>`），作为同名卷挂进 Pod；删除 StatefulSet 时 PVC 保留，再建同名 StatefulSet 时接着用。Pod 里能用 `env@` 读 `POD_NAME`、`POD_ORDINAL`，标签带 `statefulset.kubernetes.io/pod-name`。
- **CronJob 控制器**：按 `schedule` 建 Job。支持标准 5 段 cron（默认按 UTC，`spec.timeZone` 写 IANA 时区名时按那个时区的当地时间，比如 `Asia/Tokyo`；时区数据读 akd 所在机器的 /usr/share/zoneinfo（或 `$ZONEINFO`），控制面镜像里带着一份，TZif 文件末尾的夏令时规则也认；不认识的时区在创建时就被拒绝，`CRON_TZ=` 写在 schedule 里也被拒绝，和 Kubernetes 一样；夏令时开始时跳过的当地时间不触发，结束时重复的那个小时会触发两次；`*`、`*/n`、`a-b`、`a-b/n`、列表；日和星期都限定时满足其一即可）、`@hourly`/`@daily`/`@weekly`/`@monthly`/`@yearly`，以及扩展写法 `@every 30s`/`5m`/`1h`。`concurrencyPolicy` 支持 Allow / Forbid（上一个没跑完就跳过并记 `skippedRuns`）/ Replace，`suspend`，`successfulJobsHistoryLimit`（默认 3）、`failedJobsHistoryLimit`（默认 1）。控制面停机期间错过的运行只补最近一次；设了 `startingDeadlineSeconds` 时，比计划时间晚了超过这么多秒就不补，记一条 `cronjob.missed` 事件，等下一个计划时间。
- **调度器**：等价于 kube-scheduler 的 filter/score（要 `http` 工具的 Pod 优先选有上联网卡的节点，只接了 Pod 网络的节点只能访问集群里的地址）；`nodeName`、`nodeSelector`（任意节点标签精确匹配，如 `{virt: svm, l2: pass}`）、`runtimeClassName: l2`（只选装了 L2 沙箱的节点）、`kubernetes.io/hostname` 都支持；绑定前解析 env。
- **kubelet**：就是内核里的节点 agent。

**kubectl 直接对接**：官方 kubectl 可以直接连 akd（CI 里用 kubectl 1.37 跑 `scripts/kubectl-test.sh`）。kubectl 不在明文 HTTP 上发送令牌，所以要用 HTTPS：`akd --https 0.0.0.0:6443 --tls-cert server.crt --tls-key server.key`（TLS 用 rustls + ring；`scripts/gen-cert.sh DIR [主机…]` 用 openssl 生成自签名 CA 和证书），kubeconfig 里 `server: https://…:6443`、`certificate-authority: ca.crt`、`token: …`。为此实现了：

- 发现文档 `/version`、`/api`、`/api/v1`、`/apis`、`/apis/{group}/{version}`（APIResourceList，含 `pods/log`、`*/scale` 子资源和短名；`Accept` 要 `apidiscovery.k8s.io/v2` 时 `/api` 和 `/apis` 直接回聚合发现文档 APIGroupDiscoveryList，带每个组版本的资源、子资源、作用域和动词，kubectl 1.30 以上一次拿全，CRD 的组也在里面），`kubectl api-resources` 能列出全部资源；
- OpenAPI v3 文档（`openapi.rs`，`/openapi/v3` 和每个组版本一份）：Pod 规格（也是各工作负载的模板）的字段完整写出（`program`、`caps`、`fuel`、`env`、`volumes`、`resources`……），所以 `kubectl explain pod.spec.caps` 能用；每个资源的 PATCH 操作声明了 `fieldValidation` 参数和三种 patch 的 content type，所以 `kubectl apply` 不用再加 `--validate=false`（kubectl 把校验交给服务端，akd 在 `fieldValidation=Strict` 时拒绝未知的顶层字段，报 `strict decoding error: unknown field`），第二次 `kubectl apply` 按这份 schema 算 strategic merge patch。`env`、`volumes`、`volumeMounts`、`containers` 和容器的 `ports` 声明了合并键（`x-kubernetes-patch-strategy: merge`），kubectl 只发改动的元素，服务端按同样的键合并；其他列表（`caps`、`envFrom`……）声明成 atomic，整体替换；
- 服务端表格：请求头 `Accept` 带 `as=Table` 时返回 `meta.k8s.io/v1` Table，`kubectl get` 显示的列和 `akctl get` 一样；
- `metadata.annotations`（保存 kubectl apply 的 `last-applied-configuration`，所以重复 apply 显示 unchanged），时间字段是 RFC 3339；
- `fieldSelector`（list 和 watch 都支持，`kubectl delete` 等删除完成时用它，`kubectl describe` 用它查对象的事件）；
- `kubectl describe` 需要的字段：Pod 的 `spec.nodeName`（调度结果）、`status.startTime`、`conditions`、`containerStatuses`（运行中 / 已结束和退出码），Node 的 uid、创建时间和心跳时间，Deployment 的 `selector` 和可用副本数，以及 v1 Event；
- `kubectl port-forward`（`portforward.rs`）：kubectl 1.31 起默认的 WebSocket 隧道（子协议 `SPDY/3.1+portforward.k8s.io`，WebSocket 二进制消息里是 SPDY/3.1 帧）。只实现了它用到的帧（SYN_STREAM / SYN_REPLY / DATA / RST_STREAM / PING / GOAWAY / WINDOW_UPDATE）；客户端的头部块用 `inflate.rs`（照 zlib 的 puff.c 写的 DEFLATE 解压，带 SPDY 的预设字典）解，回给客户端的头部块用不压缩的 stored 块。kubectl 每接一个本地连接开一对 error / data 流；AgentScript 的服务型 Pod 只接 HTTP/1.1 请求（经节点链路的 INVOKE），所以 data 流里的字节按 HTTP/1.1 请求拆开（要 Content-Length，不支持 chunked 请求体），逐个转给 Pod，响应写成 HTTP/1.1 写回本地连接；不是 HTTP 的流量、Pod 没写的端口在 error 流里报错（kubectl 显示后退出）。原始 TCP 的端口（端口名 `tcp` / `tcp-…`）不拆：本地连接关掉写的一半时（kubectl 把它变成 data 流的 FIN），收到的全部字节（最多 64 KiB）作为一个请求交给 Pod（`INVOKE method=TCP`），输出原样写回，再回 FIN；本地连接一直不关写方向时不会有回答（`nc -N`、`shutdown(SHUT_WR)` 这类客户端可以用）。按行的端口（`line` / `line-…`）每收齐一行就转给 Pod（`INVOKE method=LINE`），回答马上写回，连接一直开着。所有本地连接共用一条 WebSocket，请求按到达顺序一个个处理。权限是 `create pods/portforward`。
- PATCH 的三种格式：merge patch、strategic merge patch（`smp.rs`：有合并键的对象列表按键合并，按字段名查表：`containers` / `env` / `volumes` 按 `name`，`volumeMounts` 按 `mountPath`，`ports` 按 `containerPort` 或 `port`，`ownerReferences` 按 `uid`，`conditions` 按 `type`；`finalizers` 做并集；支持 `$patch: delete|replace|merge`、`$setElementOrder`、`$deleteFromPrimitiveList`、`$retainKeys`；表里没有的列表整体替换。k8s 按 Go 类型上的合并键来定，这里按字段名，对 akd 认识的对象是一样的。`env` / `envFrom` 在 Pod 级别和 agent 容器里各显示一份，改了哪一份就以哪一份为准，所以 AgentScript 的写法和 `kubectl set env` 都能用）、RFC 6902 JSON patch；server-side apply（`ssa.rs`，`application/apply-patch+yaml`，`kubectl apply --server-side`）：每个对象记下每个字段管理者拥有的字段，格式和 k8s 的 `managedFields` / `FieldsV1` 一样（`f:` 键、按合并键的 `k:{…}` 列表元素、`v:` 值、`.` 元素本身；没有合并键的列表整体算一个字段），管理者按名字、操作（Apply / Update）和子资源区分。Apply 时这次配置里的字段归这个管理者；别的管理者也拥有、值又不同的字段是冲突，回 409（消息和 `details.causes` 照 k8s 的写法，kubectl 原样显示），`force=true`（`--force-conflicts`）把字段抢过来；上次 Apply 有、这次没有、别人也不拥有的字段从对象里删掉；对象不存在时创建；要求 `fieldManager`。其他写操作（create、PUT、PATCH、`scale` 子资源）把改了的字段记给这次的管理者（`?fieldManager=`，没有时取 User-Agent 斜杠前的部分）。`kubectl get -o yaml --show-managed-fields` 能看到。自定义资源也支持，列表都按整体处理；
- kubectl 的 typed 命令发的 protobuf 请求体（`pb.rs` 按 k8s 的 .proto 字段号解码）：SelfSubjectAccessReview（`auth can-i`）、ServiceAccount、TokenRequest、Namespace、ConfigMap、Secret、Role/ClusterRole、RoleBinding/ClusterRoleBinding、Service，所以 `kubectl create serviceaccount|token|rolebinding|configmap|secret|service clusterip` 都能用；其他类型的 protobuf 请求体返回 415（用 `kubectl apply`，它发 JSON）；
- Pod 规格里带一个名为 `agent` 的“容器”，`kubectl logs` 需要容器名；
- Deployment 的 Pod 的 `ownerReferences` 指向它的 ReplicaSet（带那个 ReplicaSet 的 uid），所以 `kubectl describe pod` 显示 `Controlled By: ReplicaSet/…`，`kubectl describe deployment` 显示 NewReplicaSet / OldReplicaSets，`kubectl rollout history` 读得到版本；
- 节点 Lease，所以 `kubectl describe node` 显示 Lease 一栏；表格里不放 NAMESPACE 列（kubectl 在 `-A` 时自己加）；
- `metadata.uid`（`uid.rs`）：每个存储的对象在创建时拿一个随机的 UUID（RFC 4122 第 4 版，随机数来自系统随机源，经 ring），之后更新、akd 重启（随状态快照持久化）、高可用切换主副本（随对象复制）都不变，删掉再建同名的对象拿到新的 uid。带 `Meta` 的对象记在 `Meta.uid`，命名空间、StorageClass、PV、CRD、自定义资源、ControllerRevision、节点（第一次注册时分配，记在节点的 `NodeUser` 里）各有自己的字段。控制器建的对象和老的状态文件（没有 uid）里的对象由 `uid::ensure` 在每次 API 写入和每轮控制器之后补上（老文件只补一次，下次写盘存下来）。`ownerReferences[].uid` 是属主的真 uid（`Meta.owner_uid`，建对象时记下），控制器按属主的 uid 认领 Pod 和 CronJob 的 Job，删掉重建的同名属主不会认领前一个的 Pod。不存储、从别的对象推出来的只读对象用按来源 uid 算出的第 5 版 UUID：Deployment 名下的 ReplicaSet（跟着 Deployment 的 uid）、Endpoints / EndpointSlice（跟着 Service）、节点 Lease（跟着节点）；内置的 IngressClass、PriorityClass、隐含的命名空间和它们的 default ServiceAccount 是固定的（格式同样是 UUID）。ServiceAccount 令牌绑的是 ServiceAccount 和 Pod 存储的 uid（升级前签发、写着 `sa-<序号>` / `pod-<编号>` 的令牌按序号认，序号也是每次创建都不同的）；TokenRequest 的 `boundObjectRef.uid` 和 Pod 现在的不一样时回 409。前提条件和 Kubernetes 一样：PUT 带的 `metadata.uid` 和现在的不一样（对象删掉重建过）回 409 `Precondition failed: UID in precondition`，PATCH 改 uid 回 422（不可变），DELETE 的 `preconditions.uid` / `preconditions.resourceVersion` 不对回 409（JSON 和 protobuf 的 DeleteOptions 都认）。内置类型也支持 `metadata.generateName`（前缀加 5 个随机字符）；
- `dryRun=All`（`dryrun.rs`；`kubectl apply|create|patch|delete --dry-run=server`、`kubectl diff` 发的）：所有内置类型、自定义资源和 CRD 的写操作（POST、PUT、PATCH 的三种格式和 server-side apply、DELETE 包括命名空间，子资源 `status` / `scale` / `approval` / `token` / `eviction`）都在状态的一份副本上照常处理——解析、默认值、`fieldValidation=Strict`、准入（RBAC 在进路由之前按同样的动词检查，ResourceQuota、LimitRange、PriorityClass、控制面的 `admission` Hook）、resourceVersion 和 uid 前提条件、server-side apply 的冲突——回答就是存进去以后的样子（生成的名字、uid、creationTimestamp 都填好，创建回 201，改动的 resourceVersion 是现在的，新对象的为空，和 Kubernetes 一样），然后副本丢掉。真正的状态一点不变：不写状态文件、不追加高可用日志、watch 看不到（副本上取快照只读，不分配版本号、不记变更）、不发 Event、控制器和调度器看不到。控制面 Hook 只有没有副作用的工具（`notify` 变成副本里的事件），和 `sideEffects: None` 的 webhook 一样照跑，事件参数里 `dryRun` 是 1。TokenRequest 的 dry run 不发出能用的令牌，批准 CSR 的 dry run 不签证书。DELETE 的 dryRun 在请求体的 DeleteOptions 里（JSON 或 protobuf），Eviction 在 `deleteOptions` 里；`All` 以外的值回 400 `Invalid dry run value`。

已验证的命令：`version`、`api-resources`、`explain`、`get`（表格、`-o json`、`-o jsonpath`、`-l`、`-w`、`-A`）、`get events|rs|svc|leases`、`describe pod|node|deployment|serviceaccount|configmap|pvc`、`apply`（创建、unchanged、改列表字段后再 apply、服务端字段校验）、`apply|create|patch|delete --dry-run=server`、`apply --server-side --dry-run=server`、`diff`、`replace`（带旧对象的 uid 时被拒）、`logs`、`label`、`scale deployment|rs`、`rollout history`、`auth can-i`、`auth whoami`、`create serviceaccount|token [--audience]|rolebinding|configmap|secret generic|service clusterip`、`--token=<ServiceAccount 令牌>`、`--as` / `--as-group`、`exec [-i] [-t]`、`attach [-i]`、`logs -f`、`cp`（见上）、`create -f` 一个 TokenReview（要 `--validate=false`：kubectl 对只能 create 的类型会去下载 OpenAPI v2）、`delete`。限制：`port-forward`、`attach`、`cp` 没有做；`kubectl run --image`、`kubectl create deployment|job|cronjob --image` 生成的是 OCI 镜像的容器，在内核节点上跑（见 3 节“OCI 容器镜像”）。

`akctl` 对应 kubectl：`apply -f`（YAML/JSON，存在则 merge patch，输出 created/configured/unchanged）、`get [-l 选择器] [-o json|yaml] [-w] [-A]`、`describe`（对象 YAML + 相关事件）、`logs`、`delete`、`patch -p`、`scale deployment|statefulset|replicaset`、`rollout status|undo`、`create configmap|secret --from-literal`、`create serviceaccount`、`create token`。示例清单在 `examples/manifests/`。

**还没有覆盖的部分**：Pod 的网络命名空间（每个 Pod 有自己的 IP，但都在节点的同一个网络栈里，Pod 自己发起的连接用节点地址作源地址；每个节点最多 253 个 Pod 地址，跑完的 Pod 地址马上可以再用）、跨宿主机 Pod 网络的一部分（覆盖网络是静态配置的全互联，对等宿主机要一个个写上，没有自动发现，也不靠控制面分发；没配 `--pod-net-key` 时 VXLAN 包没有加密和认证，只按对等宿主机的地址过滤；配了密钥也只是全集群共用的预共享密钥，没有每台宿主机的身份、握手和前向保密，换密钥靠手工改文件，同一台机器上节点到交换机的一段是明文，见上面“覆盖网络的加密和认证”；没有 BGP / 路由那样的三层方案；Pod 网卡的 MAC 按节点名的哈希取 16 位，几百个节点以上可能撞；模拟节点之间不过覆盖网络，跨机器时经控制面转发；控制面高可用切换主副本时，接在原来主副本 akd 里的交换机上的节点要等它重新起来，最好把交换机放在单独的 ak-podnet 上）、任意的交互式 TCP 协议（`line-…` 端口按行一问一答，程序跑一次回答一行，不能主动推送、不能等更多输入再回答，二进制协议和按长度分帧的协议用不了；`tcp-…` 端口一条连接一问一答；Agent 的 `tcp` 工具是发完再读到结尾，不能和对方来回对话）、UDP 的一部分（一个数据报一问一答，程序不能主动发数据报，也不能一次回多个；`udp` 工具只等第一个回答；port-forward 没有 UDP，和 k8s 一样）、iptables/IPVS 那样按包转发（ClusterIP 是控制面选端点、节点直连或经控制面转发；NetworkPolicy 的端口不区分 TCP 和 UDP）、原始 TCP 的来源身份（只有别的 Agent 会发 `AK-SOURCE` 那一行，集群外的客户端没有身份，有 NetworkPolicy 时被拒绝；这一行和 `X-AK-Source` 一样能被伪造）、NetworkPolicy 对节点自己发起的流量的管控（只管 Pod）、IPv6 地址（DNS 的 AAAA 回空答案）、LoadBalancer 类型的 Service（明确拒绝；ExternalName 有，DNS 回 CNAME 加目标地址，不经 services/proxy）、NodePort 的一部分（节点端口只开在控制面所在的机器上，节点自己的地址上没有；`externalTrafficPolicy`、`sessionAffinity` 不支持；集群里的 Pod 访问节点端口也走宿主机地址）、内核里的 TLS（`https://` 由控制面代发）、节点本地磁盘文件系统的一部分（akfs v2 没有链接、重命名、页缓存，见 3 节；节点本地卷不复制到别的节点，节点坏了数据就没了；控制面停机时删掉的卷不会补清，`hostPath` 的数据也不会被清理）、CSI 插件和快照、OIDC 认证（有静态令牌、ServiceAccount 令牌和客户端证书，CSR 签发的证书也能用）、`kubectl exec` 的 SPDY 协议、终端的一部分（shell 是控制面内置的，不是 POSIX sh：没有通配符、子 shell 和 `( … )`、`$( … )` 命令替换、here-doc、函数、`if` / `for` / `while`、`test` / `[`、`read`、`printf`、`2>` 这样按文件描述符的重定向（没有单独的 stderr，错误写到终端、不进管道）、`${X:-默认}` 这类参数展开、算术展开和 `~`；没写完的引号直接报错，不会出 `> ` 提示符接着读；AgentScript 命令上不能写重定向（那里 `<` `>` 是比较词，写文件用 `| tee 文件` 或 `| cat > 文件`）；管道的各段依次跑，不是并发，不能接不会结束的程序，每段 AgentScript 的输出受 Pod 输出上限（默认 64 KiB）限制、送进去的输入最多 1 MiB；写到节点本地磁盘上的卷时内容是 AgentScript 字符串，默认最长 64 KiB（`spec.agent.maxString` 能调到 1 MiB）；后台的 AgentScript 作业占着节点的一个任务槽，槽都占满时前台的 AgentScript 命令要等；挂起靠节点在工具调用前和每 4096 条指令时看一眼，纯计算的循环要到下一个检查点才停，L2 沙箱里的程序要到下一次 tick hypercall；“进程号”只在这个会话里有意义，`kill` 只能停这个会话的作业；会话断开时作业都被删掉，没有 `nohup` / `disown`；没有 curses 那样的库，全屏程序要自己用 `tty@` 和 ANSI 转义序列画；Ctrl-S/Q 流控和 Ctrl-\\ 不处理；不带 shell 的 `exec -it` 和 attach -it 里 Ctrl-Z 不起作用，attach -it 里 Ctrl-C 不发给 Pod）、按字节的交互的一部分（输出在程序调工具或每 4096 条指令时才送出，纯计算的循环里 `emit` 的东西会晚一点到；按键要经控制面一来一回）、L2 沙箱里的 Pod 的实时输出（跑完一次交回）、attach 的 `stdinOnce`（客户端断开不会关掉 Pod 的 stdin）、port-forward 的任意 TCP（`line-…` 端口按行来回，`tcp-…` 端口一条本地连接一问一答、要等本地连接关掉写方向，HTTP 端口只转 HTTP/1.1 请求，见上面“port-forward”；老的 SPDY 升级方式不支持，要 kubectl 1.31 以上）、`kubectl cp` 二进制文件和节点本地卷、准入 webhook（由内核 Hook 和控制面的 `admission` Hook 替代，不能调外部的 webhook 服务）、高可用的一部分（主副本内存里和 watch 里能看到还没提交的改动，控制器的改动不等提交；节点上只有 `RUN` 等提交；成员一次只能改一个，新副本的地址不会自动告诉节点和客户端；见上面“高可用”）、server-side apply 的一部分（字段集合不按 apiVersion 区分；自定义资源的列表按 CRD schema 的 `x-kubernetes-list-type` 合并，`map` 按 `x-kubernetes-list-map-keys`、`set` 按值，其余整体处理）、watch 的变更日志的持久化和长度（有人 watch 时，每次 API 写入、每条节点上报、每轮控制器和调度器之后都记一次快照，连着的修改各自是一条 MODIFIED；但一次写入或一轮调度里同一个对象的几步变化合成一条，变更日志只留最近 2 万条，控制面重启后清空）、PodDisruptionBudget 的一部分（NoExecute 驱逐不看 PDB；抢占尽量选不违反 PDB 的节点，实在没有才违反；没有优雅终止期）、Pod 间亲和和拓扑分布的一部分（抢占不会为了满足亲和去删 Pod；分布按实际在跑的 Pod 算）、节点上真正的设备（扩展资源只做计数，没有设备插件）、按时间的 CPU 份额（`requests.cpu` 只用来挑节点，节点上按任务槽和 PriorityClass / QoS 换算的优先级调度，`limits.cpu` 封顶的是燃料；见 3 节“中断、多核和调度”）、按 `ephemeral-storage` 调度（emptyDir 的数据在控制面上，见上面“资源请求和限制”）、OCI 容器镜像的一部分（只能跑静态 PIE 的 Linux 程序：没有线程、socket、动态链接和信号处理函数，链接在 0x400000 的程序装不进来，父子进程不并发，镜像经控制面链路整个送到节点内存里；见 3 节“OCI 容器镜像”的“还没有做的”）、CRD 的版本转换 webhook、CEL 的完整语言（`x-kubernetes-validations` 只有常用子集，见上面“自定义资源”）、OpenAPI v2（只有 v3；kubectl 用 v3）、服务端对所有嵌套字段的严格校验（顶层字段都查；Pod 规格、工作负载的 Pod 模板和 metadata 里查 Kubernetes 也没有的字段，Kubernetes 有而 akd 不用的字段照旧接受并忽略；选择器、亲和性、探针这些对象里面不查）、完整的 protobuf 和 CBOR 编码（响应只发 JSON；protobuf 请求体只认上面列出的类型和 Pod、Deployment、Job、CronJob（`kubectl create deployment|job|cronjob --image` 用它），DaemonSet、StatefulSet、ReplicaSet 的 protobuf 会得到一句说明）、模型与 Agent harness 的一部分（会话历史、执行记录、用量和预算都只在 akd 的内存里：akd 重启或高可用切换主副本后从零开始，预算也跟着重置，按月的账单级预算要外面的系统做；没有 CRD，配置是 ConfigMap 和注解；工作负载（Deployment 等）的 Pod 不继承模板里的注解，用命名空间的 ConfigMap 配；token 数在发请求之前只是按字节估算的，上下文窗口的裁剪不准，预算也是调用之后才扣，一次调用可能超出一点；限速只按调用次数，不按 token；同一轮的工具调用只有 MCP 的是并行的，节点上的按顺序跑；模型不能直接调 `ask` / `chat` / `agent` 和终端工具，导出的词的参数都是字符串；Agent 循环和工具调用的中间状态不持久化，akd 重启时正在跑的循环会失败；MCP 只有 Streamable HTTP 传输（没有老的 HTTP+SSE 的 GET 流、stdio 传输、服务器主动发的通知和请求、resources / prompts / sampling），MCP 请求由 akd 发而不是节点，节点只授权；流式输出在 Pod 的实时输出里和程序输出交错，Pod 跑完后的完整输出里没有它；`AK_LLM_CMD` 不支持工具调用；没有真的 tokenizer 和按模型的上下文长度表；评测只有 Pod 级的文本和工具检查，没有模型打分（LLM-as-judge）和多次采样统计）。

## 6.5 akv：etcd 风格的复制键值存储（`crates/ak-kv`）

照 etcd 的做法写的一个独立的复制键值存储，只用 std。目的：控制面高可用的存储换成“日志里记操作”的 etcd 模型（`ha.rs` 已经跑在它上面，见上面“高可用”），同时给集群一个能直接用的 etcd 替代品。

- **Raft**（`raft.rs`，照 go.etcd.io/raft 的结构）：核心是确定性的状态机，驱动方循环 tick / step / ready / advance。每个副本一个进度（Probe / Replicate / Snapshot）：Replicate 时**流水线复制**，不等回答连续发，最多 256 条消息在路上；被拒绝时退回 Probe，跟随者和主副本两边都按任期整段跳过（etcd 的 findConflictByTerm）。两次 ready 之间的提案**合成一批**，一次写盘、一条 AppendEntries（每条最多 1 MiB）。主副本的复制消息在自己写盘之前就发出去，自己的那一份写盘后才算进多数；跟随者的回答一定在写盘之后。**PreVote** 和 **CheckQuorum**：被隔离的副本回来不抬任期、不打断主副本；主副本一个选举周期联系不上多数就退位，跟随者在租约内不理会投票请求。**ReadIndex**：线性一致读不写日志，主副本记下提交位置，发一轮带编号的心跳，多数回了以后等状态机追上就读；跟随者把读转给主副本；同一轮里的读合成一个 ReadIndex。**成员变更**：一次一个（单步变更），配置变更是日志条目、应用时生效，同一时间只能有一个没应用完；learner 只收日志不投票，追上后提升；删掉主副本时它退位。**换主**：补齐日志后发 TimeoutNow，目标马上竞选、别人不看租约。**快照**：落后太多的副本收快照；一个选举周期没装好就重新探测。单元测试 18 个，其中一个模糊测试在随机的丢包（10%）、重复（5%）、乱序、分区、换主、日志压缩和重启（没写盘的东西丢掉）下跑 1500 步，每步检查同一任期最多一个主副本、各副本同一位置应用的是同一条，最后恢复网络检查所有副本收敛；平时跑 12 个随机种子，开发时跑过 600 个（`RAFT_SEEDS=1-600`）。
- **状态机**（`mvcc.rs`）：和 etcd v3 的 mvcc 一样的语义：每个改动的事务把全局修订号加一（事务里的改动有子修订号），每个键有 create_revision / mod_revision / version / lease，历史版本留着，可以按旧修订号读、从旧修订号开始 watch；压缩（`compaction`，以及按 `--auto-compaction-retention` 个修订号自动压缩）之后更早的读和 watch 报 compacted；事务是 compare（VERSION / CREATE / MOD / VALUE / LEASE，EQUAL / GREATER / LESS / NOT_EQUAL，可以比一个范围）后执行 success 或 failure 里的 range / put / delete / 嵌套事务，事务里的读看得到前面的写，失败的写不增加修订号；租约到期由主副本提交撤销，键跟着删掉。**日志里记的是操作**（put / delete / txn / compact / lease），所有副本按同样的顺序应用得到同样的状态（包括修订号）。
- **磁盘**（`wal.rs`）：WAL 的每条记录带 CRC-32C（有 SSE4.2 时用 CPU 的 crc32 指令），一批只 fsync 一次（只变了提交位置时不 fsync，和 etcd 一样）；重放时同一位置后来的条目覆盖前面的，最后一段末尾写了一半的记录（掉电）截掉。每应用 `--snapshot-count` 条（默认 10 万）在后台线程里写一次快照（临时文件、fsync、改名、fsync 目录），写好以后压缩日志、换一段新的 WAL、删掉旧的。
- **服务**（`node.rs`、`server.rs`）：一个线程跑事件循环（攒批、ready、写盘、应用、回答），副本之间每对一条持久的 TCP 连接、二进制编码、一次把队列里攒的消息写出去。客户端接口是 HTTP/1.1，路径、请求和回答的 JSON 和 **etcd v3 的 gRPC 网关**一样（`/v3/kv/put|range|deleterange|txn|compaction`、`/v3/watch`（分块传输，先送历史再实时送）、`/v3/lease/grant|revoke|keepalive|timetolive|leases`、`/v3/cluster/member/list|add|remove|promote`、`/v3/maintenance/status|transfer-leadership`、`/health`）：键和值 base64、64 位整数写成字符串、零值省略、错误是 `{"code","message"}` 和 gRPC 码对应的 HTTP 状态。`scripts/akv-compat.py` 给一个全新的 etcd 3.6.4 集群和一个全新的 akv 集群发同样的 46 个请求（读写、范围、limit / count_only / keys_only / 降序、按 VALUE / MOD 排序、按修订号过滤、旧修订号、各种事务和嵌套事务、ignore_value、删除、租约、watch 的历史和过滤、压缩后的读和 watch、未来修订号、各种错误），去掉 cluster_id / member_id / raft_term 以后回答**逐字节一样**。
- **gRPC**（`h2.rs`、`hpack.rs`、`pb.rs`、`grpc.rs`，只用 std）：和 JSON 网关在**同一个端口**上（etcd 也是这样）：连接开头是 HTTP/2 的连接序言（`PRI * HTTP/2.0`）就走 HTTP/2，否则是 HTTP/1.1。HTTP/2 是明文、事先知道对方说 HTTP/2（h2c prior knowledge，etcdctl 和 clientv3 用 `http://` 地址时就是这样）：SETTINGS、HEADERS / CONTINUATION、DATA（含填充）、WINDOW_UPDATE、PING、RST_STREAM、GOAWAY；HPACK 有静态表、动态表（含大小更新、淘汰）、哈夫曼编解码，单元测试跑 RFC 7541 附录 C 的全部例子；两个方向的流量控制（收的一侧每个流 1 MiB、整条连接 16 MiB 的窗口，用掉四分之一就补；发的一侧按对方的窗口和最大帧长切帧，窗口用完就排队等 WINDOW_UPDATE）；一条连接上任意多的并发流。每条连接一个读线程（解帧、解 HPACK）；写没有专门的线程：要写的线程把帧放进队列，没人在写时自己把队列写空（合并写，一次系统调用写出攒着的所有帧），读线程手里还有没处理完的帧时先不写，处理完再和 PING 确认、WINDOW_UPDATE 一起写。gRPC 的长度前缀消息、状态放在尾部（`grpc-status`、百分号编码的 `grpc-message`，出错时只发尾部），码和文字用 etcd 的 rpctypes（比如 OUT_OF_RANGE“etcdserver: mvcc: required revision has been compacted”、NOT_FOUND“etcdserver: requested lease not found”、FAILED_PRECONDITION“etcdserver: not leader”）。protobuf 是手写的编解码（字段号照 etcd 3.6 的 rpc.proto / kv.proto，proto3 的零值省略，重复的数值字段 packed 和非 packed 都认）。服务：KV 的 Range / Put / DeleteRange / Txn / Compact；Watch（双向流：一个流上多个 watch，start_revision 从历史送起，prev_kv、NOPUT / NODELETE 过滤，progress_notify（默认 10 分钟，和 etcd 一样）和进度请求，cancel，起点被压缩时先 created 再带 compact_revision 的 canceled）；Lease 的 Grant / Revoke / KeepAlive（双向流，跟随者上的续期也转给主副本）/ TimeToLive（含挂着的键）/ Leases；Cluster 的 MemberList / MemberAdd（含 learner）/ MemberRemove / MemberPromote；Maintenance 的 Status / MoveLeader / Alarm（没有告警）/ Defragment（没有可整理的，直接成功）/ Hash / HashKV（akv 自己的 CRC-32，各副本之间可以比）/ Snapshot（服务端流，32 KiB 一块）；Auth 的 AuthStatus（没开认证）和 Authenticate（“authentication is not enabled”）；`grpc.health.v1.Health/Check`。请求处理（校验、读写、错误）在 `api.rs`，JSON 网关和 gRPC 共用，所以两边一样。一元调用：本地读（serializable）在读线程上直接答；put、delete、事务和线性一致读由读线程直接把提案 / 读屏障交给事件循环（带自己的标签和这条连接共用的回答通道），两个完成线程收到结果再编码回答，不经线程池；租约、成员、维护这些交给这条连接的工作线程池（按需加线程，闲 60 秒退出）。Watch、LeaseKeepAlive、Snapshot 各一个线程。
- **命令**：`akv`（参数和 etcd 一样：`--name --data-dir --listen-client-urls --listen-peer-urls --initial-cluster --initial-cluster-state new|existing --snapshot-count --heartbeat-interval --election-timeout --auto-compaction-retention --unsafe-no-fsync`；成员名是数字时就是成员编号，否则编号由副本地址算出，和 `member add` 一样）、`akv-bench`（对 JSON 网关的闭环压测，akv 和 etcd 都能打）。镜像 `ghcr.io/zhengjr9/agent-kernel/akv`。
- **测试**：`scripts/akv-test.sh`（3 个真实进程、真实 fsync）：用官方的 etcdctl 3.6.4 走 gRPC：经跟随者 put、从别的副本 get，30 个并发的 etcdctl 写，get 的 `--rev` / `--prefix` / `--keys-only` / `--limit` / `--order` / `--count-only`，`del --prefix`，`txn -i` 走 success 和 failure，主副本上的 `watch --prefix --prev-kv` 收到经跟随者的写和删，`watch --rev` 重放历史，`lease grant` 2 秒的租约到期键被删、经跟随者 `lease keep-alive` 的租约留着，`lease timetolive --keys`、`lease list`、`lease revoke` 删掉挂着的键，`compaction` 之后 `get --rev` 和 `watch --rev` 报 compacted（文字和 etcd 一样），`endpoint status` 三个副本认同一个主副本，`endpoint health --cluster`，`endpoint hashkv` 三个副本一样，`member list`、`member add --learner`、`member promote`、`member remove`，`move-leader`，`snapshot save`，`defrag`、`alarm list`；设了 `ETCD_BIN` 时 `scripts/akv-etcdctl.py` 对全新的 etcd 和 akv 跑同样的 52 条 etcdctl 命令（put / get 的各种参数和输出格式、排序和按修订号过滤、旧的和未来的修订号、三种 `txn -i`、删除、带历史和 prev_kv 的 watch、一个流上两个 watch、租约的全套、各种错误、压缩前后、endpoint health、alarm、auth status），遮掉 cluster_id / member_id / raft_term、租约编号和耗时以后**输出完全一样**（包括退出码）。JSON 网关的检查：选主、经各个副本写入后从每个副本线性一致读到、经跟随者写入后从别的副本读到、50 个客户端并发写 5000 次没有错误、和 etcd 对照（设了 `ETCD_BIN` 时）、杀掉主副本后两个副本选出新主副本并继续读写、重启的旧主副本从 WAL 和主副本追上且不打断新主副本（PreVote）、三个全杀掉再起来数据和修订号都在、WAL 末尾写了一半时能起来并追上、`--snapshot-count 200` 时写快照并压缩日志、错过 600 次写入的副本通过快照追上、2 秒的租约到期时键被删掉而经跟随者续期的租约留着、一个副本上的 watch 收到经别的副本做的写和删、`member add --learner` 后新成员用 `--initial-cluster-state existing` 加入并追上、提升为投票成员、删掉主副本后剩下的三个选出新主副本并继续工作、`transfer-leadership` 把主副本换到指定成员。CI 里下载 etcd 3.6.4（校验 sha256）跑这些检查和对照压测。

**和 etcd 的对照压测**（`scripts/akv-bench.sh`）：同一台机器（4 个 vCPU 的 Intel Xeon 2.1 GHz 虚拟机，virtio 磁盘），两边都是 3 个副本、数据目录在同一块盘上、都开着 fsync，同一时间只跑一个集群（另一个用 SIGSTOP 停住）；键 8 字节、值 256 字节、10 万个键里随机写。每个集群测两条路：用 `akv-bench`（Rust 写的 HTTP/1.1 客户端）打 JSON 网关，用 etcd 官方的 `benchmark` 工具（Go 的 clientv3）走 gRPC；akv 的两条路在同一个端口上。数字来自 2026-12-26 的一次运行（跑的时候机器上没有别的负载）：

| 场景 | akv 网关 每秒 | 平均 | p99 | akv gRPC 每秒 | 平均 | p99 | etcd 网关 每秒 | 平均 | p99 | etcd gRPC 每秒 | 平均 | p99 |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 写，1 个客户端 | 1923 | 0.517 ms | 1.193 ms | 1472 | 0.700 ms | 1.500 ms | 932 | 1.069 ms | 1.996 ms | 1052 | 0.900 ms | 1.700 ms |
| 写，100 个客户端 | 32727 | 3.031 ms | 6.211 ms | 20525 | 4.600 ms | 11.000 ms | 8582 | 11.622 ms | 27.967 ms | 10069 | 9.800 ms | 31.300 ms |
| 写，1000 个客户端 | 38003 | 25.089 ms | 168.361 ms | 43260 | 20.700 ms | 173.800 ms | 10786 | 91.945 ms | 199.173 ms | 17424 | 55.900 ms | 152.000 ms |
| 比较后写的事务，100 个客户端 | 26872 | 3.690 ms | 8.063 ms | 18259 | 5.200 ms | 12.200 ms | 6210 | 16.075 ms | 41.780 ms | 9594 | 10.300 ms | 30.100 ms |
| 线性一致读，1 个客户端 | 3679 | 0.271 ms | 0.433 ms | 2755 | 0.400 ms | 0.500 ms | 1360 | 0.733 ms | 1.321 ms | 1664 | 0.600 ms | 1.000 ms |
| 线性一致读，100 个客户端 | 78772 | 1.255 ms | 2.445 ms | 28491 | 3.100 ms | 8.100 ms | 13840 | 7.207 ms | 20.614 ms | 21712 | 4.400 ms | 13.800 ms |
| 线性一致读，1000 个客户端 | 58417 | 16.360 ms | 34.280 ms | 76329 | 10.700 ms | 33.800 ms | 15204 | 65.080 ms | 193.201 ms | 40169 | 22.300 ms | 81.400 ms |
| 本地读（serializable），100 个客户端 | 145565 | 0.669 ms | 1.977 ms | 44179 | 1.900 ms | 5.400 ms | 16316 | 6.116 ms | 21.932 ms | 30964 | 2.800 ms | 10.600 ms |

**同一个客户端比**才公平：两边都用官方 benchmark 走 gRPC 时，akv 的写入是 etcd 的 1.4–2.5 倍（1 个客户端 1.4 倍，1000 个客户端 2.5 倍），比较后写的事务 1.9 倍，线性一致读 1.3–1.9 倍，本地读 1.4 倍；两边都用 akv-bench 打 JSON 网关时是 2.1–8.9 倍（etcd 的网关是它 gRPC 前面的一层代理，多一跳）。akv 自己的 gRPC 列比它的网关列低（100 个客户端时最明显）：benchmark 工具本身每个请求要几十微秒的 CPU，在 4 核的机器上和三个副本抢 CPU；gRPC 每个请求也比 HTTP/1.1 多做一些事（HTTP/2 的帧和 HPACK；grpc-go 客户端为了估带宽时延积，几乎每收到一个回答就发一个 PING，服务端要多写一次确认）。快的原因：状态机在内存里（没有 boltdb，只有 WAL 和快照落盘）、一批提案一次 fsync、读合成一个 ReadIndex、二进制的副本消息。这是一台 4 核的机器上、三个副本和客户端抢同一组 CPU 和同一块盘时的数字，不代表多机部署的表现；也远没有到“etcd 的 100 倍”：一个副本一次只能 fsync 一次，写入的上限由磁盘和网络往返决定，这一点 akv 和 etcd 一样。

**还没有覆盖的部分**：TLS（没有 `https://` 和客户端证书，gRPC 也只有明文的 h2c）和认证（etcd 的 auth / RBAC：`AuthStatus` 回没开，`Authenticate` 回 “authentication is not enabled”，别的 Auth 接口回 UNIMPLEMENTED）、gRPC 的压缩（gzip 的消息回 UNIMPLEMENTED；etcdctl 和 clientv3 默认不压缩）、`MemberUpdate` 和 `Downgrade`（回 UNIMPLEMENTED）、watch 的分片（`fragment`，大的回答整个送）、`member promote` 不检查 learner 有没有追上（etcd 会拒绝没追上的）、`HashKV` 的算法和 etcd 的不一样（只能在 akv 的副本之间比）、`snapshot save` 存的是 akv 自己的状态机格式（按 etcd 的样子补齐并带 SHA-256，所以 etcdctl 能存下来，但 `etcdutl snapshot restore` 用不了，akv 也还不能从它恢复）、`endpoint status` 的 DB SIZE 是键的个数（状态机在内存里，没有 boltdb 文件）、按别的字段排序和按修订号过滤只对顶层的 Range 有效（事务里的读不支持）、联合共识（joint consensus，一次换多个成员）、learner 自动提升（akv 自己不升；akd 的副本由 akd 的主副本升，见上面“高可用”）、租约的检查点（主副本换了以后租约从头计时，和 etcd 默认一样）、`--auto-compaction-mode periodic`、v2 接口、状态机不在内存里的大数据量（键值都在内存里；10 万个键 256 字节的值约占几十 MB）、快照的分块传输（一次发整个快照）、存快照时的停顿（在事件循环里编码状态机，几十毫秒；写文件在后台）。

## 6.6 多集群联邦（`akd --federation`）

仿照 Karmada / KubeFed 和 Kubernetes 的 Multi-Cluster Services API（KEP-1645）。代码在 `crates/ak-controller/src/fed/`（联邦一侧：`mod.rs` 控制器、`placement.rs` 调度和副本划分、`overrides.rs` 覆盖、`ca.rs` 联邦 CA 和网关证书、`client.rs` 访问成员 API）和 `mcs.rs`（成员一侧：clusterset DNS、跨集群调用、联邦网关），测试是 `scripts/multicluster-test.sh`。

```
                ┌──────── 联邦控制面：akd --federation fed（API、RBAC、watch、持久化都是 akd 的） ────────┐
 kubectl/akctl ─►│ Deployment/Service/ConfigMap/CR…（模板） + PropagationPolicy + OverridePolicy            │
                │ 联邦控制器（每秒一轮）：探测 → 调度 → ResourceBinding → 分发 / 回收 → 状态汇总 → MCS        │
                └──────┬─────────────────────────────┬─────────────────────────────┬─────────────────────┘
                       │ 成员的 k8s API（令牌，HTTP/HTTPS）                           │
                ┌──────▼──────┐               ┌──────▼──────┐               ┌──────▼──────┐
                │ akd m1      │◄══ mTLS ═════►│ akd m2      │◄══ mTLS ═════►│ akd m3      │  联邦网关（--fed-gateway）
                │ 节点、Pod网络│               │ 节点、Pod网络│               │ 节点、Pod网络│  证书由联邦 CA 签发
                └─────────────┘               └─────────────┘               └─────────────┘
```

**为什么是 akd 的一种模式**：联邦控制面要存任意资源（Deployment、Service、CRD 的对象……）、要认证和 RBAC、要 watch 和持久化，akd 都有；`--federation NAME` 只是不开节点网关、不跑调度器和工作负载控制器（模板放在那里不会起 Pod），改起联邦控制器。和 Karmada 用一个不带 kube-controller-manager 的 kube-apiserver 当模板存储是一个思路，官方 kubectl 照样能连（要 HTTPS 的话照常加 `--https`）。联邦的状态在 `--data-dir` 里持久化；联邦控制面本身没有做高可用（见下面“还没有覆盖的部分”）。

**API**（组 `fed.ak.agent/v1alpha1`，联邦启动时注册成 CRD，所以 kubectl / akctl 都能 get、apply、watch）：

| 资源 | 范围 | 写的人 | 内容 |
|---|---|---|---|
| `Cluster` | 集群 | `akctl fed join` | `spec.apiEndpoint`（`http://` 或 `https://`）、`secretRef`（`fed-system` 里的凭据 Secret：`token`，HTTPS 时还有 `ca.crt`）、`gatewayEndpoint`（别的成员访问它的联邦网关的地址）、`region` / `zone`（不写时取标签 `region` / `zone` / `topology.kubernetes.io/*`）；`status` 由控制器写：`Ready` 条件（原因 `ClusterReady` / `ClusterNotReady` / `ClusterUnreachable`）、`nodeSummary`、`resourceSummary`（可分配和已请求的 CPU、内存，Pod 数）、`kubernetesVersion`、`lastProbeTime` |
| `PropagationPolicy` | 命名空间 | 用户 | `resourceSelectors`（apiVersion + kind，可选 name / labelSelector）、`placement`、`failover`、`conflictResolution`、`priority`；`status.valid` 和 `Valid` 条件报解析错误 |
| `ClusterPropagationPolicy` | 集群 | 用户 | 同上，还能选集群范围的资源（ClusterRole、CRD、Hook）和任意命名空间的资源（选择器里写 `namespace`） |
| `OverridePolicy` | 命名空间 | 用户 | `resourceSelectors` + `overrideRules[].targetCluster`（clusterNames / labelSelector）+ `overriders` |
| `ResourceBinding` | 命名空间 | 控制器 | 每个被分发的资源一个（名字 `<资源名>-<kind 小写>`，集群范围资源和 Hook 的放在 `fed-system`）：`spec.clusters`（集群和副本数）、`evictedClusters`、`scheduleKey`；`status.aggregatedStatus`（每个集群：applied、appliedMessage、health、成员里对象的 status）、`readyReplicas`、`gracefulEvictionTasks`、`Scheduled` / `FullyApplied` 条件 |

成员集群里（`multicluster.x-k8s.io/v1alpha1`，联邦在成员第一次 Ready 时装上这两个 CRD）：`ServiceExport`（用户建，名字同要导出的 Service）、`ServiceImport`（联邦建：`spec.type: ClusterSetIP`、`spec.ips`、`spec.ports`，`status.clusters` 列出导出它的集群，akd 另外加了 `gateway`、`endpoints`、`backends`、`ready` 字段）。

能分发的资源：Namespace、ConfigMap、Secret、ServiceAccount、PVC、Service、Role / ClusterRole / RoleBinding / ClusterRoleBinding、NetworkPolicy、Ingress、PriorityClass、PodDisruptionBudget、Deployment、StatefulSet、DaemonSet、ReplicaSet、Job、CronJob、CustomResourceDefinition、联邦里注册了 CRD 的任意自定义资源，以及 AI Agent Hook（`apiVersion: ak.agent/v1, kind: Hook, name: <owner>`）。系统自带的对象（`default` ServiceAccount、`kube-root-ca.crt`、`system:*` 和内置的 ClusterRole、ServiceAccount 令牌 Secret、`fed-system` / `kube-system` 里的东西）不分发。

**加入**：`akctl fed join m1 --cluster-server https://10.0.1.5:6443 --cluster-ca ca.crt --cluster-token T --gateway 10.0.1.5:7443 --labels region=ap,zone=ap-a`：令牌存进 Secret `fed-system/m1-credentials`，建 Cluster，等它 Ready。令牌要有成员里的管理员权限（建 CRD、各种对象、Secret、Hook）。联邦随后：
1. 每秒探测：`/version`、`/api/v1/nodes`（Ready 节点数、可分配资源）、`/api/v1/pods`（没结束的 Pod 的 requests）；连不上、或者没有 Ready 节点就是不健康，状态有变化或者每 30 秒写一次 `Cluster.status`；
2. 成员第一次健康时（之后每 30 秒查一次）装 MCS 的 CRD，用联邦 CA 签网关证书，写进成员的 Secret `fed-system/fed-gateway`（`tls.crt`、`tls.key`、`ca.crt`、`cluster`、`federation`）。成员 akd 的 `--fed-gateway` 发现这个 Secret 就开始用它服务（换了证书自动重建 TLS 配置）。一个成员只能在一个联邦里（Secret 属于别的联邦时报错）。

**调度**（`placement.rs`，纯函数，单元测试覆盖）：
1. `clusterAffinity`：`clusterNames`、`exclude`、`labelSelector`（matchLabels / matchExpressions；`region` / `zone` 也当标签用）；只选 Ready 的集群；
2. `spreadConstraints`：按 `spreadByField`（`cluster` / `region` / `zone`）或 `spreadByLabel` 分组，选 `minGroups`..`maxGroups` 个组：已经有副本的组优先（结果稳定），再按容量（可放副本数）从大到小、按名字。组不够 `minGroups` 时调度失败（ResourceBinding 的 `Scheduled=False`，原来的结果保留）。按 `cluster` 限个数时在前面选出的 region / zone 之间轮流挑，保证每个 region 都有；
3. `replicaScheduling`（只对有整数 `spec.replicas` 的对象：Deployment、StatefulSet、ReplicaSet，以及有 `spec.replicas` 的自定义资源）：
   - `Duplicated`（默认）：每个集群完整的副本数；
   - `Divided` + `Weighted`：`staticWeightList`（第一个匹配的规则生效，没匹配的集群权重 0、不放对象）或 `dynamicWeight: AvailableReplicas`（按集群还能放几个副本：(可分配 − 已请求) / 每个副本的 requests；副本没写 requests 时按 Ready 节点数），没写权重时平分；最大余数法，余数相同时先给原来副本多的集群，再按权重、名字；
   - `Divided` + `Aggregated`：原来有副本的、容量大的先装满，尽量少用集群；都装不下时多出来的给第一个；
   - 分到 0 个的集群不放对象；总数是 0 时每个集群放一份 0 副本的（按请求起 Pod 的 Service 后端就是这样）。
4. 覆盖在划分之后：先把 `spec.replicas` 改成这个集群的份数，再按 OverridePolicy（按名字排序，规则按顺序）改：`plaintext`（JSON Pointer 的 add / replace / remove）、`labelsOverrider` / `annotationsOverrider`、`imageOverrider`（Registry / Repository / Tag 或整个镜像）、`programOverrider`（AgentScript 程序，akd 里相当于镜像）、`envOverrider`（Pod 级别和容器里的 env 都改，akd 两处合并）。

一个资源用哪条策略：同命名空间的 PropagationPolicy 优先于 ClusterPropagationPolicy，同一类里 `priority` 大的优先，再按名字。Karmada 还按选择器的精确程度排，这里没有。策略改坏了（比如 `purgeMode` 写错，解析不了）时，它的 `status.valid` 是 False、`Valid` 条件里有错误；用它的资源保留上一次 ResourceBinding 里的调度结果（`Scheduled=False`，消息是 “… is invalid; keeping the last placement”），成员里的对象不删，改好以后照常重新调度。

**分发**：发给成员的对象是模板去掉服务端字段（uid、resourceVersion、creationTimestamp、managedFields、ownerReferences、status、last-applied 注解）和成员自己分配的字段（Service 的 clusterIP / nodePort、PVC 的 volumeName、Job 的 selector、ServiceAccount 的 secrets），加上标签 `fed.ak.agent/managed-by=<联邦名>`、注解 `fed.ak.agent/binding=<命名空间>/<ResourceBinding>` 和 `fed.ak.agent/hash`（内容的哈希）。每轮对每个健康成员（并行）：GET；不存在就 POST；存在而且归这个联邦管、哈希和副本数都一样就不动，否则 PUT 整个对象（带成员里的 resourceVersion）。所以有人在成员里改了副本数会被改回来；改了别的字段不会（只比较哈希和副本数）。PUT Service 时沿用成员自己分配的 ClusterIP。**冲突**：成员里已有同名对象而且不归这个联邦管（没有标签或者属于别的联邦）时不碰它，ResourceBinding 里这个集群 `applied: false`、`appliedMessage` 说明，`FullyApplied=False`；策略写了 `conflictResolution: Overwrite` 才接管（打上标签）。**回收**：每 3 秒在每个健康成员里按标签列一遍所有能分发的种类（加上联邦里注册的 CRD），注解里的 ResourceBinding 不再把对象放在这个集群（模板删了、策略删了、调度结果变了）的就删掉；等着优雅驱逐的除外。Hook 不能改：成员里 owner 以 `fed.<联邦名>.<联邦里的 id>.` 开头的是联邦装的，内容不一样就删了重装。

**状态汇总**：读回的 status 写进 ResourceBinding 的 `aggregatedStatus`；只算健康集群的 replicas / readyReplicas / availableReplicas / updatedReplicas，加总写回联邦里的 Deployment / StatefulSet（`kubectl get deploy` 在联邦上看到的是全局的 READY，`observedGeneration` 也写上，`kubectl rollout status` 能等）。这一轮没访问到的集群沿用上一轮的状态，health 是 `Unknown`。

**故障转移**（`failover`）：
- `tolerationSeconds`（默认 60）：集群不健康（连不上，或者没有 Ready 节点）不超过这么久时它的副本原地不动（看作还健康）；超过以后从候选里去掉，副本按策略分给别的集群，ResourceBinding 记一个 `gracefulEvictionTasks`（来源集群、原来的份数、开始时间）；
- `purgeMode`：`Graciously`（默认）：别处的副本 Ready 数够了，或者过了 `gracePeriodSeconds`（默认 600），旧副本才可以删；`Immediately`：马上可以删；`Never`：不删（留给人处理）。坏掉的集群连不上时删不了，恢复后能连上时才删；
- `recovery`：`Return`（默认）：集群恢复后重新参加调度，副本按权重搬回来（多出来的那边缩容），驱逐任务结束；`Stay`：集群记进 `evictedClusters`，以后不再放这个资源（它那边的旧对象按 `purgeMode` 删掉），直到策略或者模板的副本数变了才重新调度；
- 测试里杀掉 m2 的 akd：4 秒后 web 从 4/2/2 变成 m1 5、m3 3，新副本 Ready；m2 重启（同一个 `--data-dir`）后 Return 的 web 回到 4/2/2，Stay 的 api 不回去，m2 里它的旧 Deployment 被删掉。Agent 的状态不迁移：被挪走的副本在新集群里从头开始（带检查点的迁移以后再说）。

**多集群服务**（KEP-1645 的子集）：
- 在成员 A 里给 Service 建同名的 `ServiceExport`；联邦每轮列出所有健康成员的 ServiceExport，读 Service 的端口、`status.backends`（有没有后端 Deployment）和 Endpoints 的地址数，在**每个**成员（包括 A）里建同名的 `ServiceImport`；`ServiceExport.status` 写 `Valid` / `Conflict` 条件（Service 不存在是 `ServiceNotFound`；几个集群导出的端口不一样时用最早导出的那个，其他的报 `PortConflict`）；没有集群导出了就删掉 ServiceImport；
- clusterset 虚拟 IP：每个导出的 `(命名空间, 名字)` 一个，从 10.96.255.254 往下分（ClusterIP 从 10.96.0.10 往上分，节点把 10.96.0.0/16 的请求都交给控制面），记在联邦的 ConfigMap `fed-system/clusterset-ips` 里，所有成员一样；
- DNS：每个成员的集群 DNS 把 `<svc>.<ns>.svc.clusterset.local` 解析成虚拟 IP（`netsvc.rs` 的 `cluster_lookup` 先问 `mcs::clusterset_lookup`），没有 ServiceImport 的名字是 NXDOMAIN；
- 调用：Agent 的 `call "<svc>.<ns>.svc.clusterset.local" 请求` 和发往虚拟 IP 的 `http` 照常交给自己的控制面（`CALL` / `HTTP mode=service`），控制面按 ServiceImport 选端点集群：本集群也导出了而且有后端时走本地（和普通 Service 一样，本地的 NetworkPolicy 照常检查）；否则在 Ready 的远端集群里轮流选，连不上或者对方回 503（没有后端、Service 没了）就换下一个；
- **数据路径**：Pod 网络是每个集群自己的（地址段可能重叠），集群之间不打通 Pod 网络，走联邦网关：

```
m3 的 Pod ─节点链路(CALL)─► m3 的 akd ─TLS，客户端证书 CN=m3─► m1 的 --fed-gateway ─► m1 的 akd ─节点链路(RUN/INVOKE)─► m1 的后端 Pod
                                 POST /v1/call/default/greeter                       按请求起一次性 Pod，或交给服务型 Pod
                                 GET  /v1/http/default/greeter/hello                 （和 services/proxy 一样）
   ◄────────────── ANSWER ◄──────────────── HTTP 响应 ◄────────────────── 输出 / INVOKED ◄──────────────────
```

  请求头带调用方的身份：`X-AK-Source-Namespace`、`X-AK-Source-Pod`、`X-AK-Source-Labels`、`X-AK-Source-ServiceAccount`、`X-AK-Source-Node`。服务端网关：只收联邦 CA 签的客户端证书（CN 是调用方集群）；只放行本集群导出了的 Service（否则 403）；Service 没有后端时 503（调用方换下一个集群）；按本集群的 NetworkPolicy 检查入站：调用方当成本集群里**同名命名空间**（KEP-1645 的命名空间相同性）里带这些标签的 Pod，所以 `podSelector` / `namespaceSelector`（按本集群里那个命名空间的标签）都能用；没带身份头的客户端（比如运维直接用 curl 和证书访问）当成集群外的客户端。被调用的 Pod 看到的 `CALLER` 是 `<调用方集群>:<节点>/task-<id>`。网关每个连接处理一个请求（`Connection: close`），每次调用新建一个 TLS 连接。
- **身份和信任**：联邦 CA 是 ECDSA P-256 自签名证书，第一次启动时生成，存在联邦的 Secret `fed-system/fed-ca` 里（随状态持久化）。每个成员一张网关证书（一年），CN 是集群名，SAN 是 `<集群>.gateway.fed.ak.agent` 和网关地址的 IP，extKeyUsage 同时有 serverAuth 和 clientAuth：同一张证书既当网关的服务端证书，也当它访问别的网关时的客户端证书。客户端按 `<目标集群>.gateway.fed.ak.agent` 校验服务端证书，所以拿着自己证书的 A 冒充不了 B 的网关；测试里别的 CA 签的证书、不带证书、用 m1 的证书冒充 m3 都被拒绝。ServiceAccount 跨集群的身份就是“对方网关证书担保的集群 + 它声明的命名空间、Pod 标签、ServiceAccount 名字”：**信任的粒度是集群**，一个成员集群被攻破了就能冒充它里面任何 Pod 的身份去访问别的集群导出的 Service（Istio 多集群共用根 CA 时也是这样）。目标集群的 NetworkPolicy 按标签和命名空间放行；ServiceAccount 名字只传过去、记在事件里，NetworkPolicy 本来也不按 ServiceAccount 选。调用方集群的出站 NetworkPolicy 不检查跨集群的调用（目标的标签在别的集群里，本地算不出来）。

**配置和策略同步**：RBAC（Role、ClusterRole、RoleBinding、ClusterRoleBinding）、NetworkPolicy、Hook 都是普通的可分发资源，用 ClusterPropagationPolicy 选中就发到选中的集群；测试里一条 ClusterPropagationPolicy 把 ClusterRole、RoleBinding、NetworkPolicy 和一个 `task.exit` Hook 发到三个集群，Hook 装到了每个节点上（`installed` 都是 ok），在联邦里 `akctl hook rm` 以后三个集群里也删掉了。

**退出**：`akctl fed unjoin m3` 给 Cluster 打标签 `fed.ak.agent/unjoin=true` 并等它消失；控制器删掉联邦在 m3 里建的所有东西（带 managed-by 标签的对象、ServiceImport、Hook、网关证书 Secret；装的 CRD 留着，里面可能有用户自己的 ServiceExport），再删掉 Cluster 和凭据 Secret；m3 的份额按策略分给剩下的集群。成员连不上时等 30 秒，然后只在联邦里删掉（日志里说明成员里的对象留下了）。Cluster 被直接删掉（kubectl delete）时，控制器用内存里记着的凭据尽量清理一次（联邦重启过就清理不了）。

**akctl**：`fed join|unjoin|clusters|bindings`；`get|apply|delete` 认识 `clusters`、`propagationpolicies`（`pp`）、`clusterpropagationpolicies`（`cpp`）、`overridepolicies`（`op`）、`resourcebindings`（`rb`）、`serviceexports`、`serviceimports`。

**顺带修的 akd 问题**：Deployment 缩容原来只删还没跑起来的 Pod（循环型 Pod 会自己结束），服务型 Pod 一直 Running，缩容不起作用；现在多出来的服务型 Pod 也删掉（新建的先删）。故障恢复后副本搬回来、多出来的那边缩容要靠它。`akd --pod-index-base N` 给第一个节点的 Pod 网段编号一个起点：几个集群的模拟节点在同一台机器上时 `127.10.<编号>.0/24` 都在本机回环上，要错开（多集群测试用 10、20、30）。

**还没有覆盖的部分**：联邦控制面的高可用（`--federation` 和 `--peers` 可以一起用，但联邦控制器没有只在主副本上跑的判断，没测过）；拉模式（Karmada 的 agent 装在成员里、从成员往外连）——现在是推模式，联邦要能连到每个成员的 API，并且拿着成员的管理员令牌；网关证书的私钥由联邦生成再写进成员（联邦知道所有网关的私钥，被攻破就等于所有网关被攻破），没有 CSR 流程、没有吊销，证书一年后不会自动续（每 30 秒检查一次，只在集群名、网关地址或 CA 变了时重签）；信任粒度是集群（见上）；集群之间的 Pod 网络不打通（跨集群只有经网关的 `call` / `http`，没有 `tcp` / `udp`、Pod IP 直连、headless 的 clusterset 名字 `<pod>.<cluster>.<svc>.<ns>.svc.clusterset.local`、SRV 记录、`sessionAffinity`）；端点集群的选择只有“本地优先、远端轮流”，没有按权重、拓扑或延迟；按请求起 Pod 的后端每次调用都要起一个 Pod；调用方的出站 NetworkPolicy 不管跨集群调用；ServiceImport 只有 ClusterSetIP 类型，`ips` 只有一个；漂移检测只比较内容哈希和副本数（在成员里改了别的字段不会被改回来，要等模板变）；Job 和 CronJob 不按 `parallelism` / `completions` 划分，只能 Duplicated；DaemonSet 不划分；没有 ClusterOverridePolicy 和 ClusterResourceBinding（集群范围资源的 ResourceBinding 放在 `fed-system`）；策略的选择只按 PropagationPolicy 优先于 ClusterPropagationPolicy、`priority`、名字，不按选择器的精确程度；删掉策略会删掉成员里的对象（Karmada 默认保留）；没有依赖分发（Deployment 用的 ConfigMap 要自己选上）；Namespace 不自动分发（akd 的命名空间随对象隐式存在）；资源模型里的“可放副本数”只按 CPU / 内存的 requests 估，不看节点亲和、污点和每个节点的碎片；故障判断只看 API 能不能连、有没有 Ready 节点，不看应用健康（Karmada 的 application failover）；被挪走的 Agent 不带状态（`kv` 记忆留在原来的节点上，没有检查点迁移）；ServiceImport 的状态和网关地址要等联邦下一轮（约 1 秒）才更新，导出集群挂掉以后在 `tolerationSeconds` 之前它仍在 ServiceImport 里（调用方连不上会换下一个集群）。

## 7. 线协议

一行一条消息，`VERB k=v …`，任意文本十六进制编码（见 `crates/ak-proto/src/lib.rs` 顶部注释）。

```
节点 → 控制面: HELLO（带 slots= busy= serving= finished= disk= irq= dev= feat=） HB（带 pressure=） ASK CHAT AGENT TOOLRESULT CALL API FILE HTTP RESOLVE
              RESULT（带 run= code=） IMAGE（带 digest= off=） EVENT HOOKED PONG SERVING SERVED INVOKED CRASH POWERED
              KV（记忆）CKPT（检查点）BEGIN DONE（幂等键）APPROVE（人工批准）AUDIT（Hook 的判定）
控制面 → 节点: WELCOME RUN（带 local= prio= bin= args= img= uid= gid= ckpt= resume= seq= counts= budget= approve= approve_timeout= maxstr=）
              ANSWER TOOLCALL KEEPALIVE HOOK（带 ns= user=） UNHOOK PING RESYNC INVOKE UNSERVE POLICY DISKRM CANCEL STOP CONT POWER
```

`CANCEL task=N`：控制面不再要这个任务了（Pod 被删掉，或者节点重新注册时报告的任务已经在别的节点上重跑）。节点的 Agent 在长计算里每 4096 条指令看一次链路（同时处理 RESYNC 和本节点服务型 Pod 的请求），等工具调用和 `http` 回应时也看，收到就停下，任务以 `cancelled by the control plane` 失败；L2 沙箱里的任务在下一次 tick hypercall 时停。

`STOP task=N` / `CONT task=N`：作业控制（shell 里的 Ctrl-Z、`fg`、`bg`、`kill -STOP`）。节点的 Agent 在每次调工具之前和每 4096 条指令时看一下，收到 STOP 就停在那里不往下执行（已有的输出先送上去），照常心跳、处理别的消息和本节点服务型 Pod 的请求，直到 CONT 接着跑或者 CANCEL 停下；等回答（比如 `stdin@`）时收到的 STOP 在等完之后生效。停着的任务照样占着节点的一个任务槽。

`HELLO … slots=N busy=1,2,3`：节点能同时跑 N 个普通 Pod，`busy=` 是正在跑和排队的任务（老节点只报一个号，也能解析）。`RUN … prio=P`：节点上 CPU 调度的优先级（1–3），老的控制面不带时按 2。

`RUN … bin=<路径> args=<一行一个>`：用户态程序任务（见 3 节）；再带 `img=` 时是 OCI 镜像的容器，`bin=` 在镜像里按 PATH 找，节点用 `IMAGE task= digest= off=` 分块要根文件系统归档，ANSWER 的文本是 `总长\nbase64`（见 3 节“OCI 容器镜像”）；`uid=` / `gid=` 是 Pod 的 runAsUser / runAsGroup。`RESULT … code=N`：用户态程序的退出码。`CRASH node=… text=…`：节点上次开机内核崩溃的记录（注册后发一次）。`POWER action=off|reboot` / `POWERED action=… status=ok|err`：关机和重启。

链路有三种实现：COM2 串口（所有 hypervisor 都有，QEMU 把它接到 TCP）、virtio-net 上的 TCP 连接（`net::TcpLink`）和 virtio-vsock（`virtio_vsock::VsockLink`，宿主机上经 `scripts/vsock-bridge.py` 转到网关）。协议本身一样，换链路只需要实现 `Link`。文本协议方便抓包调试。

## 8. 验证情况

在开发机（无 `/dev/kvm`，QEMU 8.2 TCG）和 GitHub Actions（另有一台开了 KVM 的 AMD EPYC 机器）上：

- `cargo test`：VM（浮点、列表、映射、遍历、字符串、正则、JSON、异常、命名值、标准库、检查点在 try / do / for 里面恢复后输出一样）、协议、agent（含 Hook 拦截、带命名空间的 Hook 和完整参数、人工批准和预算、model.before / model.after / tool.result、检查点和重放时用缓存的结果、ask 往返、消息积压、STOP 挂起到 CONT 或 CANCEL、模型驱动的 TOOLCALL：内置工具、导出的词、没授权和不能调的工具、MCP 授权，以及并发模式：两个任务槽同时跑、回答进各自的信箱、槽满了排队、RUN 后紧跟的 CANCEL、`sleep` 不占着节点、CPU 密集的任务跑着时链路照样回 PONG）、记忆的作用域和配额、批准和超时、Hook 签名、admission Hook、检查点日志、模型客户端（Anthropic / OpenAI 的请求体和回答、SSE 解析和两种流式的累加、对本地假服务器的 429 重试、401 不重试、超时重试、chunked 流式、密钥不进 Debug）、模型配置的叠加和注解只能往小改、MCP 客户端（会话编号、SSE 回答、NetworkPolicy）、harness（工具定义按配置和 caps 生成、上下文裁剪、预算、限速、执行记录和指标的格式）、评测文件的解析和打分、调度器（过滤打分、重排、任务槽、CPU 优先级的换算）、shell（`shparse.rs` 的列表、管道、引号、展开和 AgentScript 段，`shell.rs` 的内置命令、卷上的重定向、变量和 export、后台作业、Ctrl-Z / fg / bg / kill / wait，`pty.rs` 的 Ctrl-Z 和 `print_above`）单元测试全部通过；
- `scripts/agent-runtime-test.sh`（Agent 运行时，不用 QEMU，两个模拟节点）：浮点、列表、映射、JSON、字符串和正则的词在节点上跑出预期结果，失败的工具调用被 `try` 接住、任务成功；两个 Pod 的记忆互相看不见，`scope` / `shared` 的共享作用域看得见，`akctl memory ls` / `history` 列出作用域和对话；没签名的 Hook 和签错的 Hook 被拒绝（`--require-signed-hooks`），签了名的 Hook 显示注册者、命名空间和签名的密钥，team-a 的 Hook 按完整参数（URL）拒绝 team-a 的 Pod、看不见 default 的 Pod，控制面的 `admission` Hook 拒绝要 `udp` 的 Pod；`budgets: {kv@: 2}` 让第三、四次调用失败；`approval: [notify]` 的 Pod 停在 Running 等批准，bob 用 `akctl approval approve` 批准后接着跑，`kubectl create --raw /approvals/ID/deny -f` 拒绝的调用失败并被程序接住、`kubectl get --raw` 读回决定，2 秒没人管的超时；审计记录里有 hook.add、hook.deny、admission.deny、budget、approval.requested / approved / denied / expired；开了检查点的 Pod 在 sim-a 上 POST 了两步、进了第二步的慢 GET（没有副作用的调用）以后杀掉 sim-a，Pod 重新调度到 sim-b 从检查点接着跑（第 1 步的输出写着 sim-a、之后写着 sim-b，attempts=2），每一步的 POST 在服务端都只收到一次；重启控制面后记忆、批准和审计记录都还在，删掉 Pod 时它的记忆一起删掉；
- `scripts/nested-test.sh`：内核作为 L1 hypervisor 跑 L2 guest，依次收到 hypercall → 第二层缺页 → `HLT` 三次退出；再在 L2 沙箱里跑一个真实的 AgentScript 任务（20 的阶乘 + 一次 `node` 工具调用），接着跑第二个任务，确认它从干净的模板开始（写时复制的私有页收回后重新分配）。AMD 路径在 TCG 下和 CI 的真实 KVM（AMD EPYC 9V74，嵌套）下通过；Intel 路径在 CI 的真实 KVM（Intel Xeon Platinum 8370C，嵌套）下通过（`VMCALL → EPT_VIOLATION → HLT`）；
- `scripts/smoke.sh`（冒烟测试，149 项，kernel-1 用 virtio-net + TCP 连控制面、kernel-2 用串口，两个都再接一块 Pod 网卡，kernel-1 接“宿主机 A”的交换机（akd 里），kernel-2 接“宿主机 B”的交换机（单独的 ak-podnet），两台经 VXLAN（VNI 42）互联，包用同一把预共享密钥加密，中间隔着一个记录字节的 UDP 中继，B 还连着一台密钥不对的“宿主机 C”，所以内核节点之间的 Pod 流量都走加密的覆盖网络，kernel-1 还有一块 virtio-blk 磁盘，控制面开着认证、RBAC、引导令牌和持久化）：无令牌 401、错误引导令牌的节点进不来、view 用户能看不能删也读不到 Secret、ai-agent 角色能注册 Hook 但不能建 Deployment；内核在 QEMU 里自检 → akd + 2 个内核节点 → `apply` Pod / Job / Deployment → 检查 Pod 输出、`akctl describe` 列出 Pod 的 Scheduled / Completed 事件、Pod 状态里有 containerStatuses 和 spec.nodeName、Job 6/6 完成且分布到两个节点、Deployment 持续补副本、扩缩容、级联删除；YAML 清单里的 ConfigMap/Secret 注入到 Pod、Secret base64、重复 apply 无变化、过期版本号 PUT 被 409 拒绝、watch 事件流、滚动更新到 revision 2、标签选择器、回滚；Service 调用路由到后端 Agent 并拿到响应、调用不存在的服务干净地失败；kernel-1 用 DHCP 拿到 10.0.2.15 并经 TCP 注册，Node 状态里有 InternalIP，`caps: [http]` 的 Pod 调度到 kernel-1、用 `http` 工具从宿主机的 Web 服务器取回页面、podIP 是 10.0.2.15，404 让任务带着状态码失败；只读 ServiceAccount 的 Agent 用 `api` 工具读到 Pod、删 Pod 时被 403 拒绝（拒绝信息写着 ServiceAccount 名），有 edit 权限的 Agent 写出一个 ConfigMap，`default` 账号的 Agent 被拒绝，`api` 调用出现在事件流里，`akctl create token` 签发的令牌用 curl 能列 Pod、不能删 Pod；重启控制面后 ServiceAccount 令牌仍然有效、内核节点自动重连、ConfigMap / Pod 输出 / RBAC 绑定都还在且 RBAC 继续生效、新任务照常运行；内核节点上报 `virt=svm`、`l2=pass` 标签，`requireVmx` 的 Pod 和 `nodeSelector: {virt: svm, l2: pass}` 的 Pod 都调度到内核节点上跑完，`nodeSelector: {virt: vmx}` 的 Pod 因为没有 Intel 节点保持 Pending；`runtimeClassName: l2` 的 Pod 在节点内核的 L2 沙箱里跑完，kv、node 工具调用由 L1 处理，未知的 runtimeClassName 被拒绝；DaemonSet 在两个内核节点上各跑一个 Pod，StatefulSet 的 `counter-0`、`counter-1` 各自钉在一个节点上、重跑时读到自己上一次写的 kv 记忆，CronJob 每 3 秒建一个 Job 并只保留最近 2 个成功的，删除 DaemonSet/StatefulSet 时它们的 Pod 一起删掉，暂停的 CronJob 在控制面重启后仍然存在；PVC 由默认存储类动态绑定 PV，一个 Pod 往卷里写文件、另一个 Pod 只读挂载读出来，StatefulSet 的副本有自己的 PVC 并在里面计数，控制面重启后接着计数，删除 StatefulSet 后 PVC 保留，删除 PVC 后 PV 跟着删掉；kernel-1 上的 Agent 用 `http` 工具按短名和完整域名访问 Service（集群 DNS → ClusterIP → kernel-2 上起的后端 Agent），控制面的集群 DNS 给出和 `kubectl get svc` 一样的 ClusterIP，不存在的名字报 no such host，集群外用 `services/greeter/proxy` 访问到后端、view 角色被 403 拒绝，`https://` 经控制面出站拿到页面、不受信任的证书被拒绝；两个内核节点各跑一个服务型 Pod，Endpoints 列出两个 10.244.x.y 地址，带 role=client 标签的 Pod 经 Service 连续访问两次（计数保留），不带标签的 Pod 被 NetworkPolicy 拒绝，内核节点之间的请求直接走 Pod 网络，两台“宿主机”的交换机都经覆盖网络学到了对面节点的 MAC，中继记下的字节里没有 Pod 之间的 HTTP 请求和 Pod 名（两边都报了 ChaCha20-Poly1305），密钥不对的宿主机 C 上的假节点问 kernel-2 上 Pod 的 ARP 没人回答、宿主机 B 记下了认证失败，同样的 ARP 从宿主机 A 问时 kernel-2 经加密的覆盖网络回答，kernel-2 上的服务型 Pod 有自己的 10.244.x.y 地址（节点 /24 里分的），kernel-1 按 Pod IP 直连 kernel-2 时被接收方按策略拒绝并记事件，kernel-1 上两个服务型 Pod 用同一个端口、各有各的 IP，kernel-2 按 Pod IP 分别连到它们，kernel-2 上的 Agent 用 `tcp` 工具经 Service 名字和 Pod IP 连到 kernel-1 上的原始 TCP Pod（带着来源），宿主机上的客户端经 NodePort 30070 连到这个 Pod（控制面经节点链路转过去），kernel-1 上按行的 Pod 一行一行地接 kernel-2 上的 Agent 发来的两行，宿主机经 NodePort 30071 在一条连接上一行一行地问，kernel-2 上的 Agent 用 `udp` 工具经 Service 名字给 kernel-1 上的 UDP Pod 发数据报、拿回带着来源的回答，宿主机经 UDP 的 NodePort 30053 发数据报到这个 Pod，删掉策略后直连成功，`services/proxy` 访问到服务型 Pod；kernel-1 找到 virtio-blk 磁盘并挂上 akfs v2，Pod 往 hostPath 和 local-path 卷里写文件（PVC 在第一个 Pod 调度好以后才绑定，PV 钉在 kernel-1 上），重启 kernel-1 后另一个 Pod 读回两份数据，只读挂载拒绝写入，删掉 PVC 后磁盘上的文件被清掉；`limits.memory: 4Ki` 的 Pod 在内核节点上被虚拟机按 OOMKilled 终止（退出码 137），在 L2 沙箱里也一样，`limits.cpu: 10m` 把燃料封顶在一万条指令，请求 64Gi 内存的 Pod 因 Insufficient memory 保持 Pending；kernel-2（串口链路）上写了 `stdin: true` 的 Pod 等输入时 `logs -f` 已经看到它的提示，`attach -i`（`scripts/wsattach.py`，没有 kubectl）一行一行送进去马上拿到回答，`logs -f` 实时跟着、Pod 结束时结束；kernel-2 上的服务型 Pod 用 `kubectl exec -it … -- sh`（`scripts/wstty.py`，没有 kubectl）打开 shell：命令在 kernel-2 上跑、`tty@` 读到 resize 通道报的大小、原始模式下 `key@` 读到一个按键、行编辑后回车、`exit 2` 的退出码；同一个 shell 里 `node emit` 经管道送进 AgentScript 的 `STDIN`、export 的变量 `env@` 读到并经管道给 `grep`、在 `stdin@` 上等着的程序按 Ctrl-Z 挂起（经串口链路发 STOP）、`fg` 后接着读到输入；
- `scripts/kernel-test.sh`（内核，40 项 + vsock，QEMU TCG，约五分钟）：`-m 512M` 和 `-m 1G` 下的启动自检（各 27 项：帧分配器、W^X 页表和保护页、堆扩展过静态区域、用户地址空间只映射用户地址并归还所有页、hello 的输出/参数/环境变量/标准输入/退出码、`evil` 写读执行内核内存/空指针/`cli`/`hlt`/端口 I/O/`rdmsr`/栈溢出都被杀（139）、内核指针传给系统调用得到 -EFAULT、死循环被 CPU 时间上限杀掉（152，靠时钟中断打断）、内存上限、`systest` 22 项系统调用、不是 ELF 的文件（126）、两个进程同时存在时 B 读 A 的秘密页被杀而 A 的内存完好、所有进程的页都还回去了、每个 CPU 上同时跑用户程序），内存大小按 PVH 内存表认出来（511 / 1023 MiB）；virtio-rng（modern 接口）给出 256 字节种子；ACPI 关机和重启让 QEMU 退出码 0；`crashtest=stack|panic|null` 打出原因、寄存器和回溯并写进磁盘的崩溃记录，宿主机的 `akfs crash` 读得出来；文件系统三轮“写的时候随机 `kill -9` QEMU、重新开机检查”，每轮 fsck 干净、每个文件都是某一次完整写入的内容，宿主机 `akfs fsck` 也干净；一块 akfs v1 的盘迁移成 v2、文件按目录放好。然后 akd + 一个带磁盘的内核节点（磁盘上带着上面留下的崩溃记录，并用 `akfs put` 放了四个程序）：节点报告上次的崩溃（事件 + `akctl node crash`）、标签里有 `dev.virtio-blk` / `dev.virtio-rng` / `dev.acpi` / `feat.usermode`；hostPath 上的 ELF 程序作为 Pod 跑、日志是它的输出、退出码 7 成为 exitCode；写内核内存的 Pod 被杀（139）之后节点照常跑下一个 Pod；`systest` 在 hostPath 卷上 22/22；root 的 Pod 建 0700 目录、0644 文件和 0777 目录，`runAsUser: 1000` 的 Pod 读得到 0644、进不了 0700、写不了 root 的文件、在 0777 目录里建的文件属于它，同样身份的 AgentScript Pod 经 file 工具看到同样的文件和权限；ConfigMap 里 base64 的程序作为 Pod 跑；`akctl node poweroff` 让节点经 ACPI 关机、QEMU 退出码 0、记一条事件。宿主机有 `/dev/vhost-vsock` 时再起一个链路走 vsock 的节点跑一个 Pod，没有时写 SKIP（开发机上是 SKIP）。
- `scripts/podnet-crypto-test.sh`（覆盖网络加密，23 项，不用 QEMU，半分钟）：两个 `ak-podnet` 之间隔着一个记录字节的 UDP 中继（`scripts/podnet-probe.py relay`），两个假节点（和 QEMU 的 `-netdev dgram` 一样的 UDP 套接字）分别接两台交换机互发带标记的帧：没有密钥时帧送到了、线上能看到标记，启动时提示明文；同一把密钥时两个方向都送到了、线上看不到标记，计数行里有 sent / received；中继把录下的包再发一遍时一帧也不重复送达、dropped-replay 增加，中继翻转一位时帧送不到、dropped-auth 增加，之后恢复；密钥不一样、一边有密钥一边没有时都不通，两边都记下原因（认证失败、要求加密、收到读不了的加密包）；太短的密钥启动时被拒绝，`AK_PODNET_KEY` 能代替 `--key`；一边每 10 毫秒互发一帧，一边分三步改两边的密钥文件（热加载、不重启），一帧不丢、没有认证失败、两边每一步都重新加载了；换完以后只有旧密钥的交换机进不来；最后测明文和加密时单播帧来回的延迟。
- `scripts/kubectl-test.sh`：akd 开 HTTPS + 两个模拟节点，用官方 kubectl（CI 里是 1.37）跑 version、api-resources（走聚合发现文档 apidiscovery.k8s.io/v2，不再逐组请求）、get nodes/pods/statefulsets/cronjobs、apply（创建和 unchanged）、logs、label、label 选择器、`-o json`、Deployment 的 apply 和 scale、auth can-i、create serviceaccount、get sa、create token（新令牌无权限 → create rolebinding --serviceaccount 后能列 Pod、仍不能删）、create configmap、create secret generic、apply/get/describe/delete pvc、get pv、get storageclass、describe pod（节点、退出码、事件）、get events、describe node、describe deployment、get -w（表头、新 Pod 逐行出现、不重放 list 已有的对象）、get rs、describe deployment 的 NewReplicaSet、rollout history、单独的 ReplicaSet 的 apply/scale/delete、explain、服务端字段校验（顶层字段，和 Pod 模板深处拼错的字段，Kubernetes 有而 akd 不用的字段照旧接受）、改 env 和 caps 后第二次 apply、资源限制（OOMKilled、Guaranteed、Insufficient cpu）、create service clusterip 和 ClusterIP、模拟节点上的 Agent 经集群 DNS 按名字访问 Service、`kubectl get --raw …/services/greeter/proxy/hello`、describe node 的 Lease、用户 Lease、local-path 存储类和节点本地卷（文件落在模拟节点的磁盘目录里、PV 的 nodeAffinity、删 PVC 后清掉）、服务型 Pod 的 Endpoints、get/delete netpol、`-o jsonpath` 读回策略、策略允许和拒绝的客户端 Pod、策略拒绝集群外的 `services/proxy`、CronJob 的 timeZone 和 startingDeadlineSeconds（不认识的时区被拒绝）、watch 从 list 的版本号回放 ADDED / MODIFIED / DELETED、一个很快跑完的 Pod 在 watch 里依次是 Pending、Running、Succeeded、版本号单调递增、太老的版本号回 410、集群 DNS 的 SRV / PTR / AAAA（`scripts/dnsq.py`）和同一端口上的 TCP 查询、`kubectl create service externalname` 和它的 CNAME、NodePort（`kubectl create service nodeport --node-port=30080`、get svc 的 `80:30080/TCP`、curl 宿主机上的节点端口到达后端 Agent、重复的 / 范围外的 / ClusterIP 上的 nodePort 被拒绝、不写 nodePort 时分配一个并在 apply 后保持、删 Service 后端口关掉、原始 TCP 的 Pod 经节点端口可达）、Deployment 的 minReadySeconds 和 progressDeadlineSeconds（`rollout status` 报超时）、`kubectl port-forward` 把 curl 的 HTTP 请求转给服务型 Pod、非 HTTP 流量和 Pod 没写的端口被拒绝、`tcp-…` 端口经 port-forward 收原始 TCP（一条连接接一条连接）、server-side apply（创建、managedFields、和 scale 子资源冲突、`--force-conflicts`、删掉配置里去掉的字段而留下别人的、模板改动触发滚动，自定义资源上的冲突和抢占，两个管理者 apply 同一个 list-type set 时合并、各自去掉自己的值）、StatefulSet 和 DaemonSet 的滚动更新（rollout status / history / undo，Parallel，PVC 保留策略，DaemonSet 的 maxUnavailable 百分比和 maxSurge（新 Pod 先在旧 Pod 旁边起来，跑着的不少于 2 个），StatefulSet 的 maxUnavailable: 2）、CRD（apply、发现、短名和打印列、schema 默认值和校验、pattern / format / multipleOf / list-type set、CEL 规则和带 oldSelf 的转换规则、编译不过的规则和 uniqueItems: true 被拒绝、Strict 下的未知字段、kubectl scale、status 子资源、`kubectl explain`、watch、删命名空间和删 CRD 时删对象）、Ingress（apply 和 `kubectl create ingress`，按 Host 转给 Service、没有规则的 404、HTTPS 入口按 SNI 用 Ingress 里的 Secret 证书）、放不下的 Pod 的 FailedScheduling 事件被合并计数（kubectl get events 显示 `x2 over 12s`，events.k8s.io/v1 有 series）、strategic merge patch 按名字合并 env（kubectl patch、第二次 apply 删改加、kubectl set env 增删）、删掉正在等 Web 服务的 Pod 后节点马上空出来、ServiceAccount 级别关掉令牌挂载、rollout pause / resume、服务型 Pod 的 Deployment 按 maxSurge=1 / maxUnavailable=0 滚动更新和 Recreate（`rollout status` 等到完成，旧 Pod 都被换掉）、ResourceQuota（没写 cpu requests 的 Pod 被拒、LimitRange 补默认值后能建、第三个 Pod 超配额被拒、ConfigMap 个数配额、describe quota / limits）、`get endpointslices -l kubernetes.io/service-name=…`、kubectl label node / taint / cordon / uncordon，必需的 nodeAffinity（标签和 matchFields）、不容忍污点的 Pod 留在 Pending、容忍的跑到被污染的节点上、cordon 挡住新 Pod、NoExecute 驱逐正在跑的 Pod（TaintManagerEviction）、kubectl drain（cordon 后经 Eviction API 驱逐节点上的 Pod）、PodDisruptionBudget（`kubectl create pdb`、`get pdb` 的列、status 计数、minAvailable 和 maxUnavailable 同时写被拒绝、违反预算的驱逐回 429 且 Pod 留着、`kubectl drain` 停在预算上、改成 50% 后 drain 能驱逐并留下 Evicted 事件）、扩展资源（`patch node --subresource=status` 加上 example.com/gpu、有它的节点才放得下、第二个 Pod 等到第一个删掉、只写 requests 被拒绝、`requests.example.com/gpu` 的配额拒绝超出的 Pod、去掉容量）、Pod 间亲和（podAffinity 放到数据库旁边、podAntiAffinity 避开、同一区域时反亲和留 Pending 并说明原因、亲和不存在的 Pod 时 Pending、已有 Pod 的反亲和挡住新 Pod）、topologySpreadConstraints（四个偏好 sim-a 的 Pod 按 maxSkew 1 分成 2 和 2、节点没有分布用的标签时 Pending、maxSkew 0 被拒绝、matchLabelKeys 只算同版本的 Pod、nodeTaintsPolicy 的 Honor 和 Ignore）、PriorityClass（内置的系统类、准入填 priority、preemptionPolicy: Never 只排队、高优先级 Pod 为了每个节点只有一个的扩展资源抢占低优先级的并留下 Preempted 事件、抢占选没有 PDB 保护的那个节点、不认识的类被拒、系统类不能删、value 不能改）、每个 Pod 自己的 IP（同一节点上两个服务型 Pod 用同一个端口都能跑、地址在节点的 /24 podCIDR 里、按各自的 IP 访问到各自）、原始 TCP（`tcp-…` 端口的 Pod 从宿主机按 Pod IP 连上，关掉写方向和不关都能拿到回答，发给它的 HTTP 请求原样到达，Agent 的 `tcp` 工具经 Service 短名和完整域名连到它，Service 按标签选中不属于 Deployment 的 Pod；`line-…` 端口在一条连接上按行回答，按 Pod IP、经 NodePort 和经 port-forward 都行，kv 按 REQUEST_CONN 记住每条连接的计数；UDP 的 Pod 按 Pod IP 回数据报、get svc 的 `53:30053/UDP`、UDP 的 NodePort、Agent 的 `udp` 工具经 Service 名字带着身份到达、SCTP 被拒绝）、按 PriorityClass 的 scopeSelector 计数的 ResourceQuota、create / label / get / delete namespace（删命名空间删掉里面的 Pod 和 ConfigMap，default 不能删）、namespaceSelector 按命名空间标签放行 prod 命名空间的 Pod、拒绝 dev 命名空间的、create token 是 JWT、`--audience` 的令牌不能调 API 但 TokenReview 认、`/openid/v1/jwks`、`auth whoami`（ServiceAccount 令牌和 `--as`）、`--as` / `--as-group`、没有 impersonate 权限的 ServiceAccount 不能伪装、客户端证书（--client-ca 签的证书按 CN 和 O 认成用户和组、没绑定前被拒、绑到 O 组后能列 Pod、别的 CA 签的证书握手失败）、CertificateSigningRequest（`kubectl get csr` 的列、`certificate approve` 签发、签出的证书由 --client-ca 签且能登录、服务端用途被拒、`certificate deny`、签名不对的请求被拒）、`kubectl attach`（等正在跑的 Pod 结束并打印它的输出、对已结束的 Pod 拒绝、`pods/attach` 单独授权、`attach -i` 把一行行输入交给写了 `stdin: true` 的 Pod 并马上拿到回答、`logs -f` 同时实时看到这些回答、关掉 stdin 后 Pod 跑完 logs -f 跟着结束）、`exec`（环境变量、`-i`、失败退出码 1、没有 pods/exec 权限被拒绝、不留伴随 Pod、交互式 `exec -i` 的 REPL 在命令还在跑时一行一个回答、`exec -it` 在伪终端里回显、退格改行、Ctrl-D 结束输入、Ctrl-C 停下命令并删掉伴随 Pod、客户端断开时删掉伴随 Pod；`exec -it … -- sh` 的 shell：Tab 补全命令、上键取回上一条后按 Home 在行首插入、`tty@` 的终端大小和改窗口后的新大小、history、`exit 3` 的退出码，Ctrl-C 停下正在跑的命令回到提示符，`tty! noecho` 时输入不回显，空行 Ctrl-D 退出；原始模式下 `key@` 一个键一个键地读、方向键算一个键；管道送进 `exec -i … -- sh` 的每一行是一条命令、没有提示符、退出码来自 exit；shell 的管道（AgentScript 和内置命令之间，`stdin@` 一行一行地读、`STDIN` 环境变量）、`&&` `||` `;` 和 `$?`、变量和引号、export 的变量 `env@` 读到、`X=1 cmd` 只给一条命令；作业控制：`cmd &`、`jobs`、后台作业的输出插在正在编辑的半行上方再画回来、下一个提示符之前报 Done、Ctrl-Z 挂起在 `stdin@` 上等着的程序、`jobs -l`、`bg` 之后因为读终端停下（Stopped (tty input)）、`fg %1` 后接着读到输入、Ctrl-C 只停前台作业而后台的 `sleep` 还在、有作业时 `exit` 先警告、`kill %1` 报 Terminated、`sleep 1 & wait`、`exit 5` 的退出码；一直打印节点时钟的程序挂起 3 秒再 `fg`，时钟跳了一下（节点上真的停了）；管道送进 `exec -i … -- sh` 的变量、管道、`||` 和后台作业加 `wait`，没有作业消息；shell 的 `>` `>>` `<` `tee` `cat` 读写 emptyDir 和 ConfigMap 卷、节点上的程序看到同一份；hostPath 卷上的 `>` `cat` `ls` `rm` 翻译成 AgentScript 在 sim-a 上做；驱动脚本 `scripts/drive.py`，`#列x行` 改伪终端大小，`@秒` 接着读一会儿）、ephemeral-storage 和 emptyDir.sizeLimit（读回、超过 sizeLimit 的写入失败、几个 emptyDir 加起来超过 limits 的写入失败）、`cp`（拷进 emptyDir 后 exec 能读到、拷出 ConfigMap 卷目录、往只读卷拷被拒绝）、Pod 从自动挂载的路径读到自己的令牌并用它调 API、Pod 删掉后令牌失效、delete，apply 全程不加 `--validate=false`（TokenReview 那次除外），Pod 网络的名字（`ak.agent/podnet` 标签、`--host-id` 不同的模拟节点当作在别的宿主机上、Service 的请求经控制面转过去），服务端 dry run（`create` / `apply` / `patch`（merge、JSON、server-side apply）/ `delete`（包括命名空间）`--dry-run=server` 回答存进去以后的样子（uid、creationTimestamp、generateName 生成的名字，改动保留 uid 和 resourceVersion）却什么都不存，`kubectl diff` 显示改动，dry run 的 Deployment 不起 ReplicaSet 和 Pod，Strict 校验和 ResourceQuota 照样拒绝，不认识的 dryRun 值回 400，watch 只看到真的创建、没有 Event，状态文件不变），对象的 uid（随机的第 4 版 UUID、更新后不变、删了重建换新的、`kubectl replace` 带旧 uid 被拒、DELETE 的 preconditions.uid、Deployment → ReplicaSet → Pod 和 Job → Pod 的 ownerReferences 带属主的 uid、删了重建的同名 Deployment 和它的 ReplicaSet、Pod 的属主都换新 uid、akd 重启后不变、没有 uid 的老状态文件读回来补上一次之后不变），全部通过（358 项）；
- `scripts/quickstart-test.sh`（36 项）：从 README 的“Quick start”到 akv 一节抽出每条命令（`scripts/readme-steps.py`），在仓库里原样按顺序执行：构建、QEMU 里的内核自检（`[selftest] PASS`，QEMU 退出码 33）、akd + 两个内核节点 + 一个模拟节点、hello / memory 两个 Agent、两个 Hook、`akctl apply` 五个清单后 Pod 都列出、Service 有端点、allowed-client 有输出；停掉第 4 步的 akd、带证书和令牌文件在同样的端口上重启后，三个节点自己重连，官方 kubectl 经 HTTPS 列出它们，`kubectl apply`、`get pods -w`、`explain`，echo Pod 经 `kubectl wait` 变成 Ready 后经 NodePort 30007 回 `echo:hello`、经 port-forward 收原始 TCP，README 里的 `kubectl exec -it echo -- sh` 终端会话逐行照样出现（`scripts/drive.py --plain` 去掉颜色后比对）；3 副本 akv 写入后另一个副本读回；最后按会话号停掉 README 起的所有进程、端口都空出来、删掉 /tmp/akv1..3。另外检查中文、日文 README 这几节的命令、清单和终端会话和英文的一字不差（行尾注释除外）；
- `scripts/ha-test.sh`：3 个 akd 副本 + 2 个模拟节点 + 1 个走 virtio-net 的 QEMU 内核节点（给了 3 个控制面地址）：选出且只选出一个主副本，经跟随者写入的对象落到主副本并复制到跟随者，Pod 在内核节点上跑完；模拟节点和内核节点上各有一个 Pod 正在等一个 8 秒才回的 Web 服务、另有一个服务型 Pod 在跑时 `kill -9` 主副本，剩下的两个在几秒内选出新主副本，之前写的 ConfigMap 和 Pod 输出都在，3 个节点（包括内核节点）都连到新主副本，两个正在跑的 Pod 各只跑了一次（kv 里的启动次数是 1、attempts=1，有 `pod.adopted` 事件），服务型 Pod 没重启、计数接着涨，新 Pod 照常调度；旧主副本重启后作为跟随者追上状态；`kill -9` 之前刚得到确认的写入在新主副本上还在；停掉一个跟随者后写入 150 个 ConfigMap，主副本压缩日志，跟随者重启后收到快照（日志里有 installed a snapshot，`snapshotsSent` > 0），追上提交序号并有最后写的对象；两个跟随者都停掉后主副本的写入回 503（not committed by a majority）、几秒内退位、读也回 503，跟随者回来后重新选出主副本；三个副本全部停掉并删掉 `state.json` 后重启，从 akv 的 WAL 和快照恢复出主副本（任期比之前大），ConfigMap、确认过的写入和 Pod 输出都在，ConfigMap 和 Pod 的 `metadata.uid` 在切换主副本后、从日志恢复后都和原来一样；再杀掉两个副本后剩下的一个不会自己当主副本，API 返回 503，多数副本回来后重新选出主副本、数据完整；主副本的状态里记着它写的是一个个对象的操作（`/ha/status` 的 `operations`，`store` 是 akv）；在线改成员：一边连续写 120 个 ConfigMap 一边用 `akctl ha add` 加第 4 个副本并用 `akd --join` 启动，它先是 learner、追上后被升为投票成员，120 个写入都得到确认，它有全部数据、能转发读写；`akctl ha remove` 删掉一个跟随者后 3 个副本照常提交，再删掉主副本自己，它退位（`role` 是 `removed`），剩下的两个选出新主副本，之前所有的数据都在、写入照常；所有副本都开着交叉检查（`AKD_HA_CHECK=1`），切换前和最后都要求检查跑过而且没有对不上的；`cargo test` 里有 `ha.rs` 的测试（状态的改动变成一个对象一个键的 Put/Delete、再拼回来一模一样，列表和普通值互相切换，`--peers` 解析，随机改动 600 步、每步比较增量的操作和整个比较的结果以及跟随者增量应用和整个恢复的结果，进程里起 3 个副本：选主、事务提交后跟随者的状态一样、跟随者不回答读、交叉检查没有对不上，令牌不对的副本连不进集群，进程里在线加第 4 个副本、删主副本、删跟随者），`track.rs` 的测试（记下改了哪些键），Raft 本身的测试在 akv 里；
- `scripts/e2e.sh`：akd + 2 个 QEMU 内核节点 + 1 个模拟 VMX 节点，端到端检查注册、调度、Agent 记忆、ask、模型驱动的 Agent 循环（模拟模型的工具调用在内核节点上执行：kv 和 Pod 导出的词）、权限拒绝、燃料耗尽、Hook 拦截与审计、`require=vmx` 放置、内核节点被杀后任务自动重排，全部通过；
- `scripts/agent-harness-test.sh`（模型这一侧的 harness，62 项，不用 QEMU，约一分半）：akd + 两个模拟节点 + `scripts/fake-llm.py`（假的 Anthropic / OpenAI 兼容 / MCP 服务器，HTTP 和 HTTPS 各一个端口）：没有配置时 ask / chat 用模拟模型、chat 记得历史、chat-reset 忘掉、没有 ask cap 编译失败；Anthropic：密钥从 Secret 来（假服务器核对了 `x-api-key` 和 `anthropic-version`），系统提示词、temperature、max_tokens 来自 ConfigMap，请求带追踪编号，多轮对话，Secret 的键不对时报清楚的错，401 不重试；流式：`logs -f` 在 Pod 跑着时看到流式文本，程序自己的输出接在后面，`input_json_delta` 拼出工具调用；OpenAI 兼容：Agent 循环一轮里调了 kv_set、kv_get、导出的词、两个 MCP 工具，结果都送回模型，工具定义按 function 发出，执行记录里有 MCP 的工具列表、每个工具调用、token 和费用、同一个追踪编号，JSON 接口，同一轮的三个 MCP 调用并行（开始时间相差不到 0.9 秒），maxSteps 停下循环；节点上：Pod 没有 http cap 时模型拿不到 http_request（执行记录说明原因），tool.call Hook 拦下模型要的 `kv!`、放行别的，NetworkPolicy 挡住 MCP 服务器时它的工具不发给模型、执行记录写着 egress 被拒；429 按 Retry-After 重试、超时重试、503 重试后失败，都记进指标；Pod 预算、命名空间预算（几个 Pod 共用）、每分钟 2 次的限速（第三次被拒）、上下文窗口（丢掉最早的几轮、总结、总结进系统提示词）；HTTPS（`--egress-ca`）；指标的请求数、token、直方图、工具调用、费用，`akctl usage`、`akctl transcripts`、`kubectl get --raw` 读执行记录，密钥不在 akd 日志、执行记录、用量和指标里；`akctl eval examples/evals/agent.eval` 用模拟模型 6/6 通过，对假的 OpenAI 兼容服务器（`--json`）也 6/6；
- `scripts/akv-test.sh`：akv 的 3 副本集成测试（29 项 JSON 网关的检查；有 etcdctl 时再加 28 项官方 etcdctl 走 gRPC 的检查；设了 `ETCD_BIN` 时再加 4 项和 etcd 3.6.4 的对照：JSON 网关的回答逐字节一样、etcdctl 的输出一样；一共 61 项），见 6.5 节；`scripts/akv-bench.sh` 是和 etcd 的对照压测（两边都测 JSON 网关和 gRPC）；
- `scripts/multicluster-test.sh`（多集群联邦，80 项，不用 QEMU，约三分钟）：一个 `akd --federation` + 3 个成员 akd（各 2 个模拟节点，m3 的 API 走 HTTPS），见 6.6 节：加入和健康探测、Deployment 按 2:1:1 分成 4/2/2、OverridePolicy 只改 eu 集群、全局 Ready 数和每个集群的状态、改模板副本数重新划分、成员里手改的副本数被改回来、CRD 和它的对象分发到三个集群（对象的 `spec.replicas` 按 2/1/1 划分）、冲突和 Overwrite、策略改坏了保留上一次的调度结果、改 Service 时成员的 ClusterIP 不变、杀掉一个成员 akd 后的故障转移（Return 搬回来、Stay 不回去并删掉旧对象）、ServiceExport / ServiceImport、clusterset.local 的 DNS、m3 的 Agent 用 `call` 和 `http` 访问 m1 的 Service、curl 带联邦证书经网关访问（别的 CA 的证书、没有证书、冒充别的集群名都被拒绝，没导出的 Service 403）、m1 的 NetworkPolicy 按 m3 调用方 Pod 的标签放行和拒绝、RBAC / NetworkPolicy / Hook 的分发和删除、退出后成员里干净；
- `scripts/smp-test.sh`（多核和调度，29 项，QEMU TCG 上一分多钟）：内核自检在 1 / 2 / 4 个 CPU 上通过（时钟中断、`sleep`、两个不让出的忙循环靠抢占轮流跑、优先级、多核分散、睡眠锁、事件计数，以及内存和用户态的那 27 项，其中每个 CPU 上同时跑用户程序），`irq=poll` 不开中断时也通过；akd + smp-a（2 个 CPU、2 个任务槽）+ smp-b（1 个 CPU、2 个任务槽）：Node 报 `cpu` 和 `pods`（任务槽），两个 CPU 密集的 Pod 在 smp-a 上的运行区间重叠、两个 CPU 都忙（报告吞吐比），两个 `runtimeClassName: l2` 的 Pod 和一个 CPU 密集的 Pod 一起跑完，smp-b 上一个死循环的 Pod 跑着时服务型 Pod 3 秒内回答、第二个 Pod 在它结束前跑完（按节点时钟对齐；KVM 上燃料上限内的忙循环只跑七八十毫秒，所以不等它显示 Running，两个 Pod 一次提交）、两个 CPU 密集的 Pod 按时间片交替（区间重叠），抢占计数大于 0，PriorityClass 1000 的 Pod 晚开始先跑完（KVM 上节点太快时改成和低优先级的一次提交、先跑完；RUN 带 `prio=1` / `prio=3`），`sleep 1500` 睡了约 1.5 秒且只用了几十个燃料，`time` 和宿主机的时钟一致，控制台里有 APIC 定时器、MSI-X 和调度 IPI 的计数，控制面链路是中断驱动的；`AK_SMP_STRICT=1`（KVM）时还要求 2 个 CPU 的吞吐至少是 1.5 倍；
- `scripts/oci-test.sh`（OCI 容器镜像，63 项，官方 kubectl + 一个 QEMU 内核节点 + 一个模拟节点，TCG 上两分多钟）：测试里用 gcc `-static-pie` 和 rustc `+crt-static` 现场编译 `scripts/oci-progs/` 的程序，`scripts/oci-registry.py`（只用 Python 标准库的 Registry v2：Bearer 令牌、Basic 换令牌、`/_stats` 计数）现场造镜像：OCI 多架构索引（假的 linux/arm64 + linux/amd64）、Docker manifest list 和 Docker 的媒体类型、gzip 一层 + 不压缩的一层（whiteout、opaque 目录、覆盖文件、硬链接和符号链接）、要认证的私有仓库、内容和摘要对不上的层。检查：节点标签 `feat.oci`；索引里挑 amd64、Entrypoint / Cmd / Env / WorkingDir、stdout 和 stderr 进日志、imageID 是索引的摘要、Pulling / Pulled 事件、akd 和节点都校验了 sha256；command / args / env / workingDir 覆盖（退出码 7 → Failed、terminated.message）、只写 args、镜像 Env 加 Pod env 加 HOSTNAME；whiteout 删掉、opaque 目录藏掉下层；小 sh 的管道、`; && ||`、fork / execve / wait4、重定向、`$?`、`exit 3`；ConfigMap、Secret（只读，写报 EROFS）、emptyDir、节点磁盘上的 hostPath（另一个 Pod 读到前一个写的）；Rust 标准库程序（参数、环境变量、读文件、退出码 4）；本机的静态 busybox（链接在 0x400000，被拒绝、退出码 126、message 说明原因）；没有凭据 ErrImagePull → ImagePullBackOff、Failed 事件，`kubectl create secret docker-registry` 的 imagePullSecrets 拉到私有镜像，密码不对被令牌服务拒绝；摘要不对、tag 不存在、非法的 imagePullPolicy 被 API 拒绝；Never 没拉过 → ErrImageNeverPull、拉过的能用，IfNotPresent 不再问仓库，Always 重新解析清单但不重新下载 blob，akd 的缓存目录、节点内存里的缓存；OnFailure 第一次失败 → CrashLoopBackOff、lastState 退出码 2、退避后重启成功、restartCount 1，Always（默认）的容器退出 0 也重启、有 BackOff 事件；`kubectl run --image --restart=Never --command`、`kubectl create job --image`、`kubectl create deployment --image`（日志、扩到 2 个副本都在内核节点上、availableReplicas 2、删掉后容器停下）；钉在模拟节点上的镜像 Pod 不调度、FailedScheduling 写着 `cannot run container images (no feat.oci)`，AgentScript Pod 照样在模拟节点上跑。
- **未验证**：在 Firecracker / cloud-hypervisor 上的 PVH 启动；从 Docker Hub、ghcr.io 这些真实的仓库拉镜像（开发机和 CI 都只用本地的测试仓库）。

## 9. 路线图

1. ~~中断与定时器（APIC），任务抢占与超时；多核（SMP）每核一个任务槽。~~ 已经做了（见 3 节“中断、多核和调度”）；接下来：线程栈的保护页、把大锁拆细（网络栈、kv、信箱各自的锁）、服务型 Pod 的请求按 Pod 并发、设备中断分到各个 CPU、无时钟空闲、磁盘请求异步化、按时间的 CPU 份额（`requests.cpu`）。
2. 内核里的 TLS（现在 `https://` 由控制面代发）；在真的 vhost-vsock 上验证 vsock 链路；virtio-rng / vsock 用中断。
3. 用户态：fork/exec、线程、管道、信号、文件描述符；兼容 Linux 的系统调用子集（能直接跑 musl 静态程序）；服务型 Pod 用用户程序；按需分页和写时复制。
4. akfs v2：重命名和链接、页缓存、更大的事务；崩溃回溯带符号。
5. L2 沙箱：多个 L2 并发（节点已经能同时跑多个任务、也有多核了；还要每个 CPU 打开硬件虚拟化、每个 L2 一份模板外的私有页池和第二层页表）、多 vCPU 的 L2；给 L2 用 virtio 设备。
6. WASM 运行时（与 AgentScript、ELF 用户程序并存），让任意语言写的 Agent 工具跑在内核沙箱里。
7. 高可用：把新副本的地址告诉节点（WELCOME 里带控制面列表，或者跟随者替节点转发到主副本）；控制器的改动先提交再生效；字段级的增量（现在改一个对象写整个对象）；akv 的 gRPC 接口和 TLS；节点上中止任务（被重排的 Pod 在旧节点上停下来）。
8. Agent 运行时：L2 沙箱、服务型 Pod 和用户态程序的检查点；按 Pod 的累计预算（跨运行、按时间窗）；批准的分级和多人批准；Hook 签名的密钥轮换和吊销列表；把 Hook 和批准做成 CRD，`kubectl get approvals`；AgentScript 的匿名词（quotation）和高阶的 `map` / `filter`。
9. 多集群：联邦控制面的高可用、拉模式的成员 agent、网关证书的 CSR 和轮换、带检查点的 Agent 迁移、按工作负载健康的故障转移、跨集群的 `tcp` / `udp`（见 6.6 节）。

## 10. 构建与发布

- `.github/workflows/ci.yml`：单元测试 → 构建内核 → `kubectl-test.sh` → `oci-test.sh` → `smoke.sh` → `e2e.sh`（GitHub 托管 runner 上用 QEMU TCG）→ 上传内核镜像 `ak-kernel` 为构建产物；单独的 `kernel` job 编 `kernel/user`、尝试打开 vhost-vsock、跑 `kernel-test.sh`；推送到 `main` 或打 `v*` 标签时，构建并推送两个容器镜像到 GHCR：
  - `ghcr.io/zhengjr9/agent-kernel/controller`：akd + akctl
  - `ghcr.io/zhengjr9/agent-kernel/node`：QEMU + ak-kernel，参数 `<节点名> <控制面地址:端口>`
  - `ghcr.io/zhengjr9/agent-kernel/akv`：akv + akv-bench，参数和 etcd 一样
- `deploy/docker-compose.yml`：用这两个镜像在本地起控制面 + 两个内核节点。
