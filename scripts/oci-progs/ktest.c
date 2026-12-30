/* linux-kernel-test.sh 用的测试（glibc，静态和动态各编一份）：gcc -O2 -pthread [-static-pie] ktest.c
 *   ktest vdso N      AT_SYSINFO_EHDR 指向 ELF 映像，/proc/self/maps 里有 [vdso]；N 次 clock_gettime、
 *                     gettimeofday、time 走 vDSO（测试用 AK_STRACE=1 数系统调用），和系统调用读到的时间对得上、
 *                     不倒退；getcpu / sched_getcpu 给出合理的 CPU 编号
 *   ktest jobctl      作业控制：SIGSTOP 停下子进程（WUNTRACED 报 WIFSTOPPED）、停着时不跑、SIGCONT 接着跑
 *                     （WCONTINUED 报 WIFCONTINUED，SIGCHLD 的 si_code 是 CLD_STOPPED / CLD_CONTINUED）、
 *                     SIGTSTP 的默认动作是停、装了处理函数就调处理函数、kill(-pgid) 发给整个进程组、
 *                     停着的进程收到 SIGKILL 照样结束
 *   ktest inotify DIR inotify：IN_CREATE、IN_MODIFY、IN_CLOSE_WRITE、IN_MOVED_FROM / IN_MOVED_TO（同一个 cookie）、
 *                     IN_DELETE、IN_ATTRIB、IN_DELETE_SELF + IN_IGNORED，poll / epoll / 非阻塞读，inotify_rm_watch
 *   ktest fsops DIR [OTHER]  DIR 里的硬链接（链接数、共用内容、删一个名字另一个还在）、符号链接（相对和绝对、
 *                     readlink、lstat、跟随、悬空的 ENOENT）、改名（替换已有的文件、目录搬家、搬进自己下面 EINVAL）、
 *                     AF_UNIX 的 socket 文件；OTHER 是另一个文件系统里的目录（跨文件系统改名 EXDEV）
 *   ktest spin ALIGN SECS THREADS  THREADS 个线程空转 SECS 秒（ALIGN 不是 0 时先等到墙上时间是 ALIGN 的倍数，
 *                     几个 Pod 同时开始），打印这段时间里进程用了多少 CPU 毫秒（测 CPU 份额和 limits.cpu）
 *   ktest tcp IP PORT / ktest udp IP PORT  连集群外的地址（节点做源地址转换）：发一行，读回显，打印结果或者 errno
 *   ktest serve PORT NAME  多容器 Pod 的 sidecar：在 TCP PORT 和抽象名字 @NAME 的 AF_UNIX 上，每条连接读一行、
 *                     回 `side:<那一行>`；SIGTERM 时打印 `serve: SIGTERM` 退出 0
 *   ktest httpd PORT LIVE READY  按容器的探针用的 HTTP 服务器：GET /live 前 LIVE 次回 200、以后回 500，
 *                     GET /ready 前 READY 次回 503、以后回 200，别的路径回 200；SIGTERM 时打印 `httpd: SIGTERM` 退出 0
 *   ktest uconn NAME  连抽象名字 @NAME 的 AF_UNIX socket，发一行，打印回答
 *   ktest bulk IP PORT N  连过去发一行 `N`，用 poll + 非阻塞 read 读到对方关闭，打印收到的字节数和按字节的和
 *                     （测经控制面转出去的连接上的大块数据）
 *   ktest fsgsbase    AT_HWCAP2 报 FSGSBASE 时：用户态 wrgsbase 设的 GS 基址经过系统调用、时间片用完被抢占、
 *                     fork、别的线程设自己的以后都还在，arch_prctl(ARCH_GET_GS / ARCH_GET_FS) 和 rdgsbase / rdfsbase
 *                     一致；没有 FSGSBASE 时打印 `fsgsbase: not available` */
#define _GNU_SOURCE
#include <errno.h>
#include <stddef.h>
#include <pthread.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/epoll.h>
#include <sys/inotify.h>
#include <sys/stat.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define CHECK(c, ...) do { if (!(c)) { printf("FAIL " __VA_ARGS__); printf(" (errno %d)\n", errno); exit(1); } } while (0)

static long long tsns(struct timespec t) { return (long long)t.tv_sec * 1000000000LL + t.tv_nsec; }

static int vdso(int n) {
  unsigned long eh = getauxval(AT_SYSINFO_EHDR);
  CHECK(eh != 0, "AT_SYSINFO_EHDR");
  CHECK(memcmp((void *)eh, "\177ELF", 4) == 0, "vDSO ELF header");
  FILE *f = fopen("/proc/self/maps", "r");
  CHECK(f, "maps");
  char line[256];
  int seen = 0;
  while (fgets(line, sizeof line, f))
    if (strstr(line, "[vdso]")) seen = 1;
  fclose(f);
  CHECK(seen, "[vdso] in /proc/self/maps");
  struct timespec a, b, s;
  CHECK(clock_gettime(CLOCK_MONOTONIC, &a) == 0, "clock_gettime");
  long long prev = tsns(a);
  for (int i = 0; i < n; i++) {
    struct timespec t;
    clock_gettime(i % 3 == 2 ? CLOCK_BOOTTIME : CLOCK_MONOTONIC, &t);
    long long x = tsns(t);
    CHECK(x >= prev, "monotonic went backwards: %lld < %lld", x, prev);
    CHECK(t.tv_nsec >= 0 && t.tv_nsec < 1000000000, "tv_nsec range");
    prev = x;
    struct timeval tv;
    gettimeofday(&tv, 0);
    CHECK(tv.tv_usec >= 0 && tv.tv_usec < 1000000, "tv_usec range");
    (void)time(0);
  }
  /* 系统调用读到的时间和 vDSO 的对得上（只发这一次 clock_gettime 系统调用） */
  CHECK(clock_gettime(CLOCK_REALTIME, &a) == 0, "realtime");
  CHECK(syscall(SYS_clock_gettime, CLOCK_REALTIME, &s) == 0, "syscall clock_gettime");
  CHECK(clock_gettime(CLOCK_REALTIME, &b) == 0, "realtime 2");
  CHECK(tsns(a) <= tsns(s) && tsns(s) <= tsns(b), "syscall time between two vDSO reads: %lld %lld %lld",
        tsns(a), tsns(s), tsns(b));
  struct timeval tv;
  gettimeofday(&tv, 0);
  time_t t = time(0);
  CHECK(llabs((long long)tv.tv_sec - (long long)a.tv_sec) <= 2 && llabs((long long)t - (long long)a.tv_sec) <= 2,
        "gettimeofday / time agree with clock_gettime");
  CHECK(a.tv_sec > 1600000000, "wall clock looks real: %ld", (long)a.tv_sec);
  unsigned c = 99, node = 99;
  CHECK(getcpu(&c, &node) == 0, "getcpu");
  long ncpu = sysconf(_SC_NPROCESSORS_ONLN);
  CHECK(c < (unsigned)ncpu && node == 0, "getcpu cpu=%u node=%u ncpu=%ld", c, node, ncpu);
  CHECK(sched_getcpu() >= 0, "sched_getcpu");
  printf("vdso: %d x (clock_gettime + gettimeofday + time) in user mode, cpu %u of %ld\n", n, c, ncpu);
  return 0;
}

static volatile int chld_code[8], nchld;
static void on_chld(int s, siginfo_t *si, void *u) {
  (void)s; (void)u;
  if (nchld < 8) chld_code[nchld++] = si->si_code;
}
static volatile int got_tstp;
static void on_tstp(int s) { (void)s; got_tstp++; }

static int jobctl(void) {
  struct sigaction sa = {0};
  sa.sa_sigaction = on_chld;
  sa.sa_flags = SA_SIGINFO | SA_RESTART;
  sigaction(SIGCHLD, &sa, 0);
  int fds[2];
  CHECK(pipe(fds) == 0, "pipe");
  pid_t p = fork();
  if (p == 0) {
    close(fds[0]);
    for (;;) {
      char c = 'x';
      if (write(fds[1], &c, 1) != 1) _exit(1);
      usleep(20000);
    }
  }
  close(fds[1]);
  fcntl(fds[0], F_SETFL, O_NONBLOCK);
  char buf[256];
  usleep(100000);
  CHECK(kill(p, SIGSTOP) == 0, "kill SIGSTOP");
  int st;
  CHECK(waitpid(p, &st, WUNTRACED) == p && WIFSTOPPED(st) && WSTOPSIG(st) == SIGSTOP, "WUNTRACED reports the stop: %#x", st);
  /* 停着的时候不往管道里写 */
  usleep(50000);
  while (read(fds[0], buf, sizeof buf) > 0) {}
  usleep(200000);
  ssize_t k = read(fds[0], buf, sizeof buf);
  CHECK(k < 0 && errno == EAGAIN, "a stopped child does not run (read %zd)", k);
  CHECK(waitpid(p, &st, WNOHANG | WUNTRACED) == 0, "the stop is reported once");
  CHECK(kill(p, SIGCONT) == 0, "kill SIGCONT");
  CHECK(waitpid(p, &st, WCONTINUED) == p && WIFCONTINUED(st), "WCONTINUED reports the continue: %#x", st);
  usleep(200000);
  k = read(fds[0], buf, sizeof buf);
  CHECK(k > 0, "it runs again after SIGCONT");
  /* SIGTSTP：默认动作是停 */
  CHECK(kill(p, SIGTSTP) == 0, "SIGTSTP");
  CHECK(waitpid(p, &st, WUNTRACED) == p && WIFSTOPPED(st) && WSTOPSIG(st) == SIGTSTP, "SIGTSTP stops it: %#x", st);
  /* 停着的进程收到 SIGKILL 照样结束 */
  CHECK(kill(p, SIGKILL) == 0, "SIGKILL");
  CHECK(waitpid(p, &st, 0) == p && WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL, "SIGKILL ends a stopped child: %#x", st);
  int stopped = 0, cont = 0;
  for (int i = 0; i < nchld; i++) {
    if (chld_code[i] == CLD_STOPPED) stopped++;
    if (chld_code[i] == CLD_CONTINUED) cont++;
  }
  CHECK(stopped == 2 && cont == 1, "SIGCHLD si_code: %d stopped, %d continued (of %d)", stopped, cont, nchld);
  /* 装了 SIGTSTP 处理函数：调处理函数，不停 */
  pid_t q = fork();
  if (q == 0) {
    signal(SIGTSTP, on_tstp);
    while (!got_tstp) usleep(1000);
    _exit(got_tstp == 1 ? 9 : 1);
  }
  usleep(100000);
  kill(q, SIGTSTP);
  CHECK(waitpid(q, &st, 0) == q && WIFEXITED(st) && WEXITSTATUS(st) == 9, "SIGTSTP with a handler runs the handler: %#x", st);
  /* 进程组：两个子进程放进一个新组，kill(-pgid) 两个都收到 */
  pid_t g1 = fork();
  if (g1 == 0) { setpgid(0, 0); pause(); _exit(0); }
  setpgid(g1, g1);
  pid_t g2 = fork();
  if (g2 == 0) { setpgid(0, g1); pause(); _exit(0); }
  setpgid(g2, g1);
  usleep(100000);
  CHECK(getpgid(g2) == g1, "getpgid");
  CHECK(kill(-g1, SIGUSR1) == 0, "kill(-pgid)");
  int n = 0;
  for (int i = 0; i < 2; i++) {
    pid_t w = waitpid(-g1, &st, 0);
    if ((w == g1 || w == g2) && WIFSIGNALED(st) && WTERMSIG(st) == SIGUSR1) n++;
  }
  CHECK(n == 2, "both members of the process group got the signal (%d)", n);
  printf("jobctl: SIGSTOP / SIGCONT / SIGTSTP, WUNTRACED / WCONTINUED, CLD_STOPPED / CLD_CONTINUED, process groups ok\n");
  return 0;
}

struct ev { unsigned mask, cookie; char name[64]; };
static int rd_events(int fd, struct ev *out, int max) {
  char buf[4096] __attribute__((aligned(8)));
  ssize_t k = read(fd, buf, sizeof buf);
  if (k <= 0) return 0;
  int n = 0;
  for (char *p = buf; p < buf + k && n < max;) {
    struct inotify_event *e = (struct inotify_event *)p;
    out[n].mask = e->mask;
    out[n].cookie = e->cookie;
    snprintf(out[n].name, sizeof out[n].name, "%s", e->len ? e->name : "");
    n++;
    p += sizeof *e + e->len;
  }
  return n;
}
static int find(struct ev *e, int n, unsigned mask, const char *name) {
  for (int i = 0; i < n; i++)
    if ((e[i].mask & mask) == mask && !strcmp(e[i].name, name)) return i;
  return -1;
}

static int inotify(const char *dir) {
  mkdir(dir, 0755);
  int in = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
  CHECK(in >= 0, "inotify_init1");
  int wd = inotify_add_watch(in, dir, IN_ALL_EVENTS);
  CHECK(wd > 0, "inotify_add_watch");
  struct ev e[64];
  char raw[64];
  CHECK(read(in, raw, sizeof raw) < 0 && errno == EAGAIN, "nothing yet (EAGAIN)");
  char p1[256], p2[256];
  snprintf(p1, sizeof p1, "%s/a.txt", dir);
  snprintf(p2, sizeof p2, "%s/b.txt", dir);
  int fd = open(p1, O_WRONLY | O_CREAT | O_TRUNC, 0644);
  CHECK(fd >= 0, "create");
  CHECK(write(fd, "hello", 5) == 5, "write");
  close(fd);
  struct pollfd pf = {in, POLLIN, 0};
  CHECK(poll(&pf, 1, 1000) == 1 && (pf.revents & POLLIN), "poll says readable");
  int n = rd_events(in, e, 64);
  CHECK(find(e, n, IN_CREATE, "a.txt") >= 0, "IN_CREATE a.txt (%d events)", n);
  CHECK(find(e, n, IN_MODIFY, "a.txt") >= 0, "IN_MODIFY");
  CHECK(find(e, n, IN_CLOSE_WRITE, "a.txt") >= 0, "IN_CLOSE_WRITE");
  CHECK(find(e, n, IN_CREATE, "a.txt") < find(e, n, IN_CLOSE_WRITE, "a.txt"), "in order");
  CHECK(rename(p1, p2) == 0, "rename");
  chmod(p2, 0600);
  int ep = epoll_create1(0);
  struct epoll_event ee = {.events = EPOLLIN};
  CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, in, &ee) == 0, "epoll_ctl");
  CHECK(epoll_wait(ep, &ee, 1, 1000) == 1, "epoll says readable");
  n = rd_events(in, e, 64);
  int f = find(e, n, IN_MOVED_FROM, "a.txt"), t = find(e, n, IN_MOVED_TO, "b.txt");
  CHECK(f >= 0 && t >= 0 && e[f].cookie != 0 && e[f].cookie == e[t].cookie, "IN_MOVED_FROM / IN_MOVED_TO with the same cookie");
  CHECK(find(e, n, IN_ATTRIB, "b.txt") >= 0, "IN_ATTRIB (chmod)");
  CHECK(unlink(p2) == 0, "unlink");
  n = rd_events(in, e, 64);
  CHECK(find(e, n, IN_DELETE, "b.txt") >= 0, "IN_DELETE");
  char sub[256];
  snprintf(sub, sizeof sub, "%s/sub", dir);
  mkdir(sub, 0755);
  n = rd_events(in, e, 64);
  CHECK(find(e, n, IN_CREATE | IN_ISDIR, "sub") >= 0, "IN_CREATE|IN_ISDIR for a directory");
  int wd2 = inotify_add_watch(in, sub, IN_CREATE | IN_DELETE_SELF);
  CHECK(wd2 > 0 && wd2 != wd, "second watch");
  CHECK(inotify_rm_watch(in, wd) == 0, "inotify_rm_watch");
  n = rd_events(in, e, 64);
  CHECK(n >= 1 && (e[n - 1].mask & IN_IGNORED), "IN_IGNORED after inotify_rm_watch");
  char x[300];
  snprintf(x, sizeof x, "%s/x", sub);
  close(open(x, O_CREAT | O_WRONLY, 0644));
  unlink(x);
  CHECK(rmdir(sub) == 0, "rmdir");
  n = rd_events(in, e, 64);
  CHECK(find(e, n, IN_CREATE, "x") >= 0, "IN_CREATE in the second watch");
  CHECK(find(e, n, IN_DELETE, "x") < 0, "IN_DELETE not in its mask");
  CHECK(find(e, n, IN_DELETE_SELF, "") >= 0 && (e[n - 1].mask & IN_IGNORED), "IN_DELETE_SELF then IN_IGNORED when the directory goes");
  close(in);
  printf("inotify: create / modify / close_write / moved_from+to / attrib / delete / delete_self / ignored ok\n");
  return 0;
}

static void put(const char *p, const char *s) {
  int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0644);
  CHECK(fd >= 0, "create %s", p);
  CHECK(write(fd, s, strlen(s)) == (ssize_t)strlen(s), "write %s", p);
  close(fd);
}
static char *get(const char *p) {
  static char buf[256];
  int fd = open(p, O_RDONLY);
  if (fd < 0) return 0;
  ssize_t k = read(fd, buf, sizeof buf - 1);
  close(fd);
  buf[k < 0 ? 0 : k] = 0;
  return buf;
}

static int fsops(const char *dir, const char *other) {
  char a[300], b[300], c[300], l[300], abs[300], d1[300], d2[300], x[400], sk[300];
  mkdir(dir, 0755);
  snprintf(a, sizeof a, "%s/a", dir);
  snprintf(b, sizeof b, "%s/b", dir);
  snprintf(c, sizeof c, "%s/c", dir);
  snprintf(l, sizeof l, "%s/l", dir);
  snprintf(abs, sizeof abs, "%s/abs", dir);
  snprintf(d1, sizeof d1, "%s/d1", dir);
  snprintf(d2, sizeof d2, "%s/d2", dir);
  snprintf(sk, sizeof sk, "%s/s.sock", dir);
  /* 硬链接 */
  put(a, "one");
  CHECK(link(a, b) == 0, "link");
  struct stat sa, sb;
  CHECK(stat(a, &sa) == 0 && stat(b, &sb) == 0, "stat");
  CHECK(sa.st_nlink == 2 && sb.st_nlink == 2 && sa.st_ino == sb.st_ino, "nlink %lu %lu ino %lu %lu",
        (unsigned long)sa.st_nlink, (unsigned long)sb.st_nlink, (unsigned long)sa.st_ino, (unsigned long)sb.st_ino);
  int fd = open(b, O_WRONLY | O_APPEND);
  CHECK(fd >= 0 && write(fd, "+two", 4) == 4, "append via the second name");
  close(fd);
  CHECK(!strcmp(get(a), "one+two"), "both names share the content: %s", get(a));
  CHECK(link(a, b) < 0 && errno == EEXIST, "link onto an existing name: EEXIST");
  CHECK(unlink(a) == 0, "unlink one name");
  CHECK(stat(b, &sb) == 0 && sb.st_nlink == 1 && !strcmp(get(b), "one+two"), "the other name keeps the data");
  /* 符号链接 */
  CHECK(symlink("b", l) == 0, "symlink relative");
  char t[256] = {0};
  CHECK(readlink(l, t, sizeof t) == 1 && t[0] == 'b', "readlink: %s", t);
  struct stat sl;
  CHECK(lstat(l, &sl) == 0 && S_ISLNK(sl.st_mode), "lstat says S_IFLNK (%o)", sl.st_mode);
  CHECK(stat(l, &sl) == 0 && S_ISREG(sl.st_mode), "stat follows the link");
  CHECK(get(l) && !strcmp(get(l), "one+two"), "open follows the link");
  CHECK(symlink("/etc/hostname", abs) == 0, "symlink absolute");
  CHECK(get(abs) && strlen(get(abs)) > 0, "an absolute target is resolved from the container root");
  snprintf(x, sizeof x, "%s/dangling", dir);
  CHECK(symlink("nowhere", x) == 0, "dangling symlink");
  CHECK(open(x, O_RDONLY) < 0 && errno == ENOENT, "a dangling link gives ENOENT");
  CHECK(unlink(x) == 0 && unlink(abs) == 0, "unlink links");
  /* 改名 */
  CHECK(rename(b, c) == 0, "rename");
  CHECK(access(b, F_OK) < 0 && !strcmp(get(c), "one+two"), "renamed");
  put(b, "replaced");
  CHECK(rename(c, b) == 0 && !strcmp(get(b), "one+two") && access(c, F_OK) < 0, "rename replaces an existing file");
  CHECK(get(l) && !strcmp(get(l), "one+two"), "the relative link points at the new file");
  mkdir(d1, 0755);
  snprintf(x, sizeof x, "%s/x", d1);
  put(x, "in d1");
  CHECK(rename(d1, d2) == 0, "rename a directory");
  snprintf(x, sizeof x, "%s/x", d2);
  CHECK(get(x) && !strcmp(get(x), "in d1"), "its contents moved with it");
  snprintf(x, sizeof x, "%s/inner", d2);
  CHECK(rename(d2, x) < 0 && errno == EINVAL, "moving a directory into itself: EINVAL");
  if (other) {
    char o[300];
    snprintf(o, sizeof o, "%s/moved", other);
    CHECK(rename(b, o) < 0 && errno == EXDEV, "rename to another file system: EXDEV (%d)", errno);
  }
  /* AF_UNIX 的 socket 文件 */
  unlink(sk);
  int s = socket(AF_UNIX, SOCK_STREAM, 0);
  struct sockaddr_un un = {.sun_family = AF_UNIX};
  snprintf(un.sun_path, sizeof un.sun_path, "%.100s", sk);
  CHECK(bind(s, (struct sockaddr *)&un, sizeof un) == 0, "bind %s", sk);
  CHECK(listen(s, 4) == 0, "listen");
  struct stat ss;
  CHECK(stat(sk, &ss) == 0 && S_ISSOCK(ss.st_mode), "the socket file is S_IFSOCK (%o)", ss.st_mode);
  pid_t p = fork();
  if (p == 0) {
    int cfd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (connect(cfd, (struct sockaddr *)&un, sizeof un) != 0) _exit(1);
    if (write(cfd, "ping", 4) != 4) _exit(2);
    _exit(0);
  }
  int cfd = accept(s, 0, 0);
  CHECK(cfd >= 0, "accept");
  char buf[8] = {0};
  CHECK(read(cfd, buf, 4) == 4 && !strcmp(buf, "ping"), "data over the socket file: %s", buf);
  int st;
  CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0, "client: %#x", st);
  close(cfd);
  close(s);
  CHECK(unlink(sk) == 0, "unlink the socket file");
  printf("fsops: hard links, symlinks, rename and AF_UNIX socket files in %s ok\n", dir);
  return 0;
}

static volatile int spin_stop;
static void *spinner(void *a) {
  volatile unsigned long n = 0;
  while (!spin_stop) n++;
  return a;
}

static long long cpu_ms(void) {
  struct timespec t;
  clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &t);
  return t.tv_sec * 1000LL + t.tv_nsec / 1000000;
}

static int spin(int align, int secs, int threads) {
  if (align > 0) {
    struct timespec now;
    clock_gettime(CLOCK_REALTIME, &now);
    long long ms = now.tv_sec * 1000LL + now.tv_nsec / 1000000;
    long long next = (ms / (align * 1000LL) + 1) * align * 1000LL;
    usleep((useconds_t)((next - ms) * 1000));
  }
  long long c0 = cpu_ms();
  struct timespec a, b;
  clock_gettime(CLOCK_MONOTONIC, &a);
  pthread_t t[16];
  for (int i = 0; i < threads && i < 16; i++) pthread_create(&t[i], 0, spinner, 0);
  usleep((useconds_t)secs * 1000000);
  spin_stop = 1;
  for (int i = 0; i < threads && i < 16; i++) pthread_join(t[i], 0);
  clock_gettime(CLOCK_MONOTONIC, &b);
  long long wall = (tsns(b) - tsns(a)) / 1000000;
  printf("spin: %d threads for %lld ms wall used %lld ms cpu\n", threads, wall, cpu_ms() - c0);
  return 0;
}

#include <arpa/inet.h>
#include <netinet/in.h>
static int egress(int tcp, const char *ip, int port) {
  struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(port)};
  inet_pton(AF_INET, ip, &a.sin_addr);
  int s = socket(AF_INET, tcp ? SOCK_STREAM : SOCK_DGRAM, 0);
  struct timeval tv = {.tv_sec = 3};
  setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
  if (connect(s, (struct sockaddr *)&a, sizeof a) != 0) {
    printf("%s %s:%d: connect error %d (%s)\n", tcp ? "tcp" : "udp", ip, port, errno, strerror(errno));
    return 3;
  }
  const char *msg = "hello from a pod\n";
  if (send(s, msg, strlen(msg), 0) < 0) {
    printf("%s %s:%d: send error %d\n", tcp ? "tcp" : "udp", ip, port, errno);
    return 3;
  }
  char buf[256] = {0};
  ssize_t k = recv(s, buf, sizeof buf - 1, 0);
  if (k <= 0) {
    printf("%s %s:%d: no answer (errno %d)\n", tcp ? "tcp" : "udp", ip, port, errno);
    return 4;
  }
  buf[strcspn(buf, "\n")] = 0;
  struct sockaddr_in me;
  socklen_t ml = sizeof me;
  getsockname(s, (struct sockaddr *)&me, &ml);
  char mine[32];
  inet_ntop(AF_INET, &me.sin_addr, mine, sizeof mine);
  printf("%s %s:%d: answer \"%s\" (local address %s)\n", tcp ? "tcp" : "udp", ip, port, buf, mine);
  return 0;
}

static volatile sig_atomic_t got_term;
static void on_term(int s) { (void)s; got_term = 1; }

static void answer(int c) {
  char buf[256] = {0};
  ssize_t k = read(c, buf, sizeof buf - 1);
  if (k > 0) {
    buf[strcspn(buf, "\n")] = 0;
    char out[300];
    int n = snprintf(out, sizeof out, "side:%s\n", buf);
    if (write(c, out, n) < 0) printf("serve: write error %d\n", errno);
    printf("serve: answered \"%s\"\n", buf);
  }
  close(c);
}

static int serve(int port, const char *name) {
  struct sigaction sa = {.sa_handler = on_term};
  sigaction(SIGTERM, &sa, 0);
  int t = socket(AF_INET, SOCK_STREAM, 0), one = 1;
  setsockopt(t, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
  struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(port)};
  CHECK(bind(t, (struct sockaddr *)&a, sizeof a) == 0 && listen(t, 8) == 0, "listen on %d", port);
  int u = socket(AF_UNIX, SOCK_STREAM, 0);
  struct sockaddr_un ua = {.sun_family = AF_UNIX};
  size_t nl = strlen(name);
  memcpy(ua.sun_path + 1, name, nl);
  CHECK(bind(u, (struct sockaddr *)&ua, offsetof(struct sockaddr_un, sun_path) + 1 + nl) == 0 && listen(u, 8) == 0,
        "bind @%s", name);
  printf("serve: listening on %d and @%s (pid %d)\n", port, name, getpid());
  while (!got_term) {
    struct pollfd p[2] = {{.fd = t, .events = POLLIN}, {.fd = u, .events = POLLIN}};
    if (poll(p, 2, -1) < 0) continue;
    for (int i = 0; i < 2; i++)
      if (p[i].revents & POLLIN) {
        int c = accept(p[i].fd, 0, 0);
        if (c >= 0) answer(c);
      }
  }
  printf("serve: SIGTERM\n");
  return 0;
}

static int httpd(int port, long live, long ready) {
  struct sigaction sa = {.sa_handler = on_term};
  sigaction(SIGTERM, &sa, 0);
  int t = socket(AF_INET, SOCK_STREAM, 0), one = 1;
  setsockopt(t, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
  struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(port)};
  CHECK(bind(t, (struct sockaddr *)&a, sizeof a) == 0 && listen(t, 8) == 0, "listen on %d", port);
  printf("httpd: listening on %d (pid %d)\n", port, getpid());
  long nlive = 0, nready = 0;
  while (!got_term) {
    struct pollfd p = {.fd = t, .events = POLLIN};
    if (poll(&p, 1, -1) <= 0 || !(p.revents & POLLIN)) continue;
    int c = accept(t, 0, 0);
    if (c < 0) continue;
    char buf[512] = {0};
    ssize_t k = read(c, buf, sizeof buf - 1);
    if (k > 0) {
      int code = 200;
      if (!strncmp(buf, "GET /live", 9)) code = nlive++ < live ? 200 : 500;
      else if (!strncmp(buf, "GET /ready", 10)) code = nready++ < ready ? 503 : 200;
      char out[200];
      int n = snprintf(out, sizeof out, "HTTP/1.0 %d X\r\nContent-Length: 2\r\nConnection: close\r\n\r\n%d\n", code,
                       code / 100);
      if (write(c, out, n) < 0) printf("httpd: write error %d\n", errno);
      buf[strcspn(buf, "\r\n")] = 0;
      printf("httpd: %s -> %d\n", buf, code);
    }
    close(c);
  }
  printf("httpd: SIGTERM\n");
  return 0;
}

static int uconn(const char *name) {
  int u = socket(AF_UNIX, SOCK_STREAM, 0);
  struct sockaddr_un ua = {.sun_family = AF_UNIX};
  size_t nl = strlen(name);
  memcpy(ua.sun_path + 1, name, nl);
  if (connect(u, (struct sockaddr *)&ua, offsetof(struct sockaddr_un, sun_path) + 1 + nl) != 0) {
    printf("uconn @%s: connect error %d (%s)\n", name, errno, strerror(errno));
    return 3;
  }
  const char *msg = "hello over a unix socket\n";
  CHECK(write(u, msg, strlen(msg)) > 0, "write");
  char buf[256] = {0};
  ssize_t k = read(u, buf, sizeof buf - 1);
  buf[k > 0 ? strcspn(buf, "\n") : 0] = 0;
  printf("uconn @%s: answer \"%s\" (my pid %d)\n", name, buf, getpid());
  return 0;
}

static int bulk(const char *ip, int port, long n) {
  struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(port)};
  inet_pton(AF_INET, ip, &a.sin_addr);
  int s = socket(AF_INET, SOCK_STREAM, 0);
  if (connect(s, (struct sockaddr *)&a, sizeof a) != 0) {
    printf("bulk %s:%d: connect error %d\n", ip, port, errno);
    return 3;
  }
  char req[32];
  int k = snprintf(req, sizeof req, "%ld\n", n);
  CHECK(write(s, req, k) == k, "write");
  fcntl(s, F_SETFL, O_NONBLOCK);
  long got = 0;
  unsigned long sum = 0;
  char buf[8192];
  for (;;) {
    struct pollfd p = {.fd = s, .events = POLLIN};
    CHECK(poll(&p, 1, 10000) == 1, "poll timed out after %ld bytes", got);
    ssize_t r = read(s, buf, sizeof buf);
    if (r == 0) break;
    if (r < 0 && errno == EAGAIN) continue;
    CHECK(r > 0, "read");
    for (ssize_t i = 0; i < r; i++) sum += (unsigned char)buf[i];
    got += r;
  }
  printf("bulk: %ld bytes sum %lu\n", got, sum);
  return 0;
}

#include <asm/prctl.h>
static unsigned long rdgs(void) { unsigned long v; __asm__ volatile("rdgsbase %0" : "=r"(v)); return v; }
static unsigned long rdfs(void) { unsigned long v; __asm__ volatile("rdfsbase %0" : "=r"(v)); return v; }
static void wrgs(unsigned long v) { __asm__ volatile("wrgsbase %0" ::"r"(v) : "memory"); }
static unsigned long gs0(void) { unsigned long v; __asm__ volatile("movq %%gs:0, %0" : "=r"(v)); return v; }
static unsigned long blk_main[2] = {0x1111, 0}, blk_thr[2] = {0x2222, 0};
static volatile int thr_ok;
static void *gs_thread(void *x) {
  (void)x;
  wrgs((unsigned long)blk_thr);
  for (volatile long i = 0; i < 20000000; i++) {}
  thr_ok = rdgs() == (unsigned long)blk_thr && gs0() == 0x2222;
  return 0;
}

static int fsgsbase(void) {
  if (!(getauxval(AT_HWCAP2) & 2)) {
    printf("fsgsbase: not available\n");
    return 0;
  }
  wrgs((unsigned long)blk_main);
  CHECK(gs0() == 0x1111, "gs:0 after wrgsbase");
  for (int i = 0; i < 50; i++) {
    getppid();
    usleep(1000);
  }
  for (volatile long i = 0; i < 100000000; i++) {}
  CHECK(rdgs() == (unsigned long)blk_main && gs0() == 0x1111, "GS base survives system calls, sleeps and preemption");
  unsigned long k = 0, f = 0;
  CHECK(syscall(SYS_arch_prctl, ARCH_GET_GS, &k) == 0 && k == (unsigned long)blk_main, "ARCH_GET_GS %lx", k);
  CHECK(syscall(SYS_arch_prctl, ARCH_GET_FS, &f) == 0 && f == rdfs() && f != 0, "ARCH_GET_FS %lx vs rdfsbase %lx", f, rdfs());
  pthread_t t;
  pthread_create(&t, 0, gs_thread, 0);
  pthread_join(t, 0);
  CHECK(thr_ok, "a thread's own GS base");
  CHECK(rdgs() == (unsigned long)blk_main, "the main thread's GS base is unchanged by the thread");
  pid_t c = fork();
  if (c == 0) _exit(rdgs() == (unsigned long)blk_main && gs0() == 0x1111 ? 0 : 1);
  int st;
  CHECK(waitpid(c, &st, 0) == c && WIFEXITED(st) && WEXITSTATUS(st) == 0, "the GS base is inherited by fork");
  CHECK(syscall(SYS_arch_prctl, ARCH_SET_GS, (unsigned long)blk_thr) == 0 && rdgs() == (unsigned long)blk_thr, "ARCH_SET_GS");
  wrgs(0);
  printf("fsgsbase: ok\n");
  return 0;
}

int main(int argc, char **argv) {
  setvbuf(stdout, 0, _IONBF, 0);
  if (argc < 2) return 2;
  if (!strcmp(argv[1], "vdso")) return vdso(argc > 2 ? atoi(argv[2]) : 1000);
  if (!strcmp(argv[1], "jobctl")) return jobctl();
  if (!strcmp(argv[1], "inotify")) return inotify(argc > 2 ? argv[2] : "/tmp/watched");
  if (!strcmp(argv[1], "tcp") || !strcmp(argv[1], "udp")) return egress(argv[1][0] == 't', argv[2], atoi(argv[3]));
  if (!strcmp(argv[1], "spin")) return spin(atoi(argv[2]), atoi(argv[3]), atoi(argv[4]));
  if (!strcmp(argv[1], "serve")) return serve(atoi(argv[2]), argc > 3 ? argv[3] : "ktest");
  if (!strcmp(argv[1], "httpd")) return httpd(atoi(argv[2]), atol(argv[3]), atol(argv[4]));
  if (!strcmp(argv[1], "uconn")) return uconn(argv[2]);
  if (!strcmp(argv[1], "fsgsbase")) return fsgsbase();
  if (!strcmp(argv[1], "bulk")) return bulk(argv[2], atoi(argv[3]), atol(argv[4]));
  if (!strcmp(argv[1], "fsops")) return fsops(argc > 2 ? argv[2] : "/tmp/fs", argc > 3 ? argv[3] : 0);
  return 2;
}
