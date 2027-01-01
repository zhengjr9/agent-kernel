/* akfs-test.sh 用的文件系统测试（glibc）：gcc -O2 -pthread -static-pie fstest.c
 *   fstest locks DIR
 *       一个 Pod 里的文件锁：DIR 是节点磁盘上的卷（hostPath），另外在 /tmp（容器的内存文件系统）上各做一遍：
 *       POSIX 记录锁（F_SETLK 冲突 EAGAIN、F_GETLK 报主人的 pid 和范围、范围拆分、读锁共享、F_SETLKW 等到
 *       对方放锁、关掉同一个文件的另一个描述符放掉进程的锁、子进程不继承、两个进程互等 EDEADLK、线程共用进程的锁）、
 *       OFD 锁（同一个进程的两个打开的文件互相冲突、dup 和 fork 共用、最后一个描述符关掉才放）、
 *       flock（LOCK_SH 共享、LOCK_EX | LOCK_NB 是 EWOULDBLOCK、和记录锁互不相干、LOCK_UN）、
 *       卷上硬链接的两个名字是同一个文件，/proc/locks 列出锁。最后打：locks: N checks ok
 *   fstest counter FILE KIND PROCS ITERS
 *       fork PROCS 个进程，每个做 ITERS 次：加写锁（KIND 是 fcntl / ofd / flock，阻塞地等）、读出文件里的
 *       十进制数、sched_yield 几次、写回加 1 的数、fsync、放锁。几个 Pod 一起跑同一个文件时最后的数要对上。
 *       打：counter: KIND PROCS x ITERS done
 *   fstest times DIR
 *       访问时间和 utimensat：DIR 上新文件的 atime = mtime = ctime；utimensat 设的 atime / mtime 读得回来、
 *       ctime 是现在；relatime：atime 不比 mtime 新时读一下就更新，比 mtime 新、又不到一天时读了不变，
 *       一天以前的读了更新；UTIME_OMIT、UTIME_NOW、futimens（NULL 路径）、utimes；/tmp 上的 mtime 也能设。
 *       打：times: N checks ok
 *   fstest wb FILE
 *       节点磁盘的回写缓存：4 KiB 一次写 3 MiB（不 fsync），/proc/meminfo 的 Dirty 看得到、stat 的长度对、
 *       读回来对；fsync 以后 Dirty 降下来；两个描述符交替 O_APPEND；ftruncate 截短、加长（中间是 0）。
 *       打：wb: N checks ok, wrote 3 MiB in W ms, fsync F ms, Dirty A kB before fsync, B kB after
 *   fstest hold FILE MARK MS     加写锁（F_SETLK）、建 MARK、拿着 MS 毫秒再退出（退出放锁）
 *   fstest probe FILE MARK       等 MARK 出现，F_SETLK 要 EAGAIN、F_GETLK 要报别的 Pod（l_pid 0）的写锁，
 *                                再 F_SETLKW 等到拿到：probe: blocked ok, waited W ms
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int checks;
#define CHECK(c, ...)                                             \
  do {                                                            \
    if (!(c)) {                                                   \
      printf("FAIL line %d: ", __LINE__);                         \
      printf(__VA_ARGS__);                                        \
      printf(" (errno %d)\n", errno);                             \
      fflush(stdout);                                             \
      exit(1);                                                    \
    }                                                             \
    checks++;                                                     \
  } while (0)

static long now_ms(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}
static void sleep_ms(long ms) {
  struct timespec t = {ms / 1000, (ms % 1000) * 1000000};
  nanosleep(&t, 0);
}

static int lk(int fd, int cmd, short type, off_t start, off_t len) {
  struct flock l = {.l_type = type, .l_whence = SEEK_SET, .l_start = start, .l_len = len};
  return fcntl(fd, cmd, &l);
}
static struct flock getlk(int fd, int cmd, short type, off_t start, off_t len) {
  struct flock l = {.l_type = type, .l_whence = SEEK_SET, .l_start = start, .l_len = len};
  if (fcntl(fd, cmd, &l) != 0) l.l_type = -1;
  return l;
}

/* 管道上的一个字节：父子进程对步子 */
static void put(int fd) { char c = 1; CHECK(write(fd, &c, 1) == 1, "pipe write"); }
static void get(int fd) { char c; CHECK(read(fd, &c, 1) == 1, "pipe read"); }

static int child_status(pid_t p) {
  int st = 0;
  CHECK(waitpid(p, &st, 0) == p, "waitpid");
  return WIFEXITED(st) ? WEXITSTATUS(st) : 128 + WTERMSIG(st);
}

static void *thread_lock(void *arg) {
  int fd = *(int *)arg;
  /* 同一个进程的另一个线程：POSIX 锁属于进程，不冲突 */
  return (void *)(long)lk(fd, F_SETLK, F_WRLCK, 0, 10);
}

static void posix_locks(const char *path) {
  int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
  CHECK(fd >= 0, "open %s", path);
  CHECK(write(fd, "0123456789abcdefghij", 20) == 20, "write");
  CHECK(lk(fd, F_SETLK, F_WRLCK, 0, 10) == 0, "F_SETLK wr [0,10)");
  CHECK(lk(fd, F_SETLK, F_RDLCK, 20, 0) == 0, "F_SETLK rd [20,EOF)");
  /* 线程共用进程的锁 */
  pthread_t th;
  void *tr;
  CHECK(pthread_create(&th, 0, thread_lock, &fd) == 0, "pthread_create");
  pthread_join(th, &tr);
  CHECK(tr == 0, "thread F_SETLK on the process's own lock");
  int p2c[2], c2p[2];
  CHECK(pipe(p2c) == 0 && pipe(c2p) == 0, "pipe");
  pid_t me = getpid();
  pid_t c = fork();
  if (c == 0) {
    /* 子进程不继承 POSIX 锁：父进程的锁挡住它 */
    errno = 0;
    CHECK(lk(fd, F_SETLK, F_WRLCK, 5, 1) == -1 && (errno == EAGAIN || errno == EACCES), "child conflicts");
    struct flock g = getlk(fd, F_GETLK, F_WRLCK, 0, 0);
    CHECK(g.l_type == F_WRLCK && g.l_pid == me && g.l_start == 0 && g.l_len == 10,
          "F_GETLK: type %d pid %d (parent %d) start %ld len %ld", g.l_type, g.l_pid, me, (long)g.l_start,
          (long)g.l_len);
    /* 读锁和父进程的读锁共享；不冲突的范围随便加 */
    CHECK(lk(fd, F_SETLK, F_RDLCK, 25, 5) == 0, "child rd lock shares");
    CHECK(lk(fd, F_SETLK, F_WRLCK, 10, 10) == 0, "child wr [10,20)");
    g = getlk(fd, F_GETLK, F_WRLCK, 10, 10);
    CHECK(g.l_type == F_UNLCK, "F_GETLK on own lock reports unlocked (got %d)", g.l_type);
    put(c2p[1]);
    /* 等父进程在 [0,10) 上放开一段：F_SETLKW 睡到那时 */
    long t0 = now_ms();
    CHECK(lk(fd, F_SETLKW, F_WRLCK, 3, 2) == 0, "child F_SETLKW");
    CHECK(now_ms() - t0 >= 150, "child F_SETLKW returned after %ld ms", now_ms() - t0);
    put(c2p[1]);
    get(p2c[0]);
    /* 父进程拿着 [20,EOF) 的读锁、在等 [10,20)（子进程的）：子进程再等父进程的 [0,3) 就是死锁 */
    sleep_ms(100);
    errno = 0;
    CHECK(lk(fd, F_SETLKW, F_WRLCK, 0, 3) == -1 && errno == EDEADLK, "EDEADLK");
    /* 放掉 [10,20)：父进程拿到 */
    CHECK(lk(fd, F_SETLK, F_UNLCK, 10, 10) == 0, "child unlock");
    get(p2c[0]);
    printf("  child checks %d\n", checks);
    fflush(stdout);
    _exit(0);
  }
  get(c2p[0]);
  sleep_ms(200);
  /* 放开 [3,5)：[0,10) 拆成 [0,3) 和 [5,10) */
  CHECK(lk(fd, F_SETLK, F_UNLCK, 3, 2) == 0, "unlock the middle");
  get(c2p[0]);
  put(p2c[1]);
  CHECK(lk(fd, F_SETLKW, F_WRLCK, 10, 5) == 0, "parent F_SETLKW after the child's EDEADLK");
  put(p2c[1]);
  CHECK(child_status(c) == 0, "child failed");
  /* 关掉同一个文件的另一个描述符：进程在这个文件上的锁都放掉 */
  int fd2 = open(path, O_RDONLY);
  CHECK(fd2 >= 0, "reopen");
  close(fd2);
  c = fork();
  if (c == 0) {
    CHECK(lk(fd, F_SETLK, F_WRLCK, 0, 0) == 0, "locks released by closing another fd");
    _exit(0);
  }
  CHECK(child_status(c) == 0, "child after close");
  /* 读锁要读打开，写锁要写打开 */
  int ro = open(path, O_RDONLY);
  errno = 0;
  CHECK(lk(ro, F_SETLK, F_WRLCK, 0, 1) == -1 && errno == EBADF, "wr lock on O_RDONLY is EBADF");
  close(ro);
  close(fd);
  close(p2c[0]); close(p2c[1]); close(c2p[0]); close(c2p[1]);
}

static void ofd_locks(const char *path) {
  int a = open(path, O_RDWR | O_CREAT, 0644);
  int b = open(path, O_RDWR);
  CHECK(a >= 0 && b >= 0, "open");
  CHECK(lk(a, F_OFD_SETLK, F_WRLCK, 0, 100) == 0, "OFD wr lock");
  errno = 0;
  CHECK(lk(b, F_OFD_SETLK, F_WRLCK, 50, 1) == -1 && errno == EAGAIN, "second OFD of the same process conflicts");
  struct flock g = getlk(b, F_OFD_GETLK, F_RDLCK, 0, 0);
  CHECK(g.l_type == F_WRLCK && g.l_pid == -1 && g.l_len == 100, "F_OFD_GETLK: type %d pid %d len %ld", g.l_type,
        g.l_pid, (long)g.l_len);
  /* 同一个进程的 POSIX 锁也被 OFD 锁挡住（不同的主人） */
  errno = 0;
  CHECK(lk(b, F_SETLK, F_RDLCK, 0, 1) == -1 && errno == EAGAIN, "posix vs ofd");
  /* l_pid 不是 0：EINVAL */
  struct flock bad = {.l_type = F_RDLCK, .l_whence = SEEK_SET, .l_pid = 1};
  errno = 0;
  CHECK(fcntl(b, F_OFD_SETLK, &bad) == -1 && errno == EINVAL, "OFD with l_pid EINVAL");
  /* dup 共用：关掉原来的描述符锁还在 */
  int d = dup(a);
  close(a);
  errno = 0;
  CHECK(lk(b, F_OFD_SETLK, F_RDLCK, 0, 1) == -1 && errno == EAGAIN, "lock stays while a dup is open");
  /* fork 共用：子进程用同一个打开的文件再加锁不冲突 */
  pid_t c = fork();
  if (c == 0) {
    CHECK(lk(d, F_OFD_SETLK, F_WRLCK, 0, 200) == 0, "child shares the OFD lock");
    _exit(0);
  }
  CHECK(child_status(c) == 0, "ofd child");
  close(d);
  /* 最后一个描述符关掉（子进程的那份也退出了）：锁放掉 */
  CHECK(lk(b, F_OFD_SETLKW, F_WRLCK, 0, 0) == 0, "lock released with the last fd");
  close(b);
}

static void flocks(const char *path) {
  int a = open(path, O_RDONLY | O_CREAT, 0644);
  int b = open(path, O_RDONLY);
  CHECK(a >= 0 && b >= 0, "open");
  CHECK(flock(a, LOCK_SH) == 0, "LOCK_SH");
  CHECK(flock(b, LOCK_SH | LOCK_NB) == 0, "two LOCK_SH share");
  errno = 0;
  CHECK(flock(b, LOCK_EX | LOCK_NB) == -1 && errno == EWOULDBLOCK, "LOCK_EX|LOCK_NB vs LOCK_SH");
  /* flock 和记录锁互不相干（O_RDONLY 也能 flock） */
  CHECK(lk(b, F_SETLK, F_RDLCK, 0, 0) == 0, "record lock ignores flock");
  CHECK(flock(a, LOCK_UN) == 0, "LOCK_UN");
  CHECK(flock(b, LOCK_EX | LOCK_NB) == 0, "LOCK_EX after the other unlocked");
  int p[2];
  CHECK(pipe(p) == 0, "pipe");
  pid_t c = fork();
  if (c == 0) {
    /* 继承来的 a、b 是父进程的打开的文件（flock 的主人）：关掉自己这份，不然父进程关了也放不掉 */
    close(a);
    close(b);
    int x = open(path, O_RDONLY);
    long t0 = now_ms();
    put(p[1]);
    CHECK(flock(x, LOCK_EX) == 0, "blocking LOCK_EX");
    CHECK(now_ms() - t0 >= 150, "blocking flock returned after %ld ms", now_ms() - t0);
    _exit(0);
  }
  get(p[0]);
  sleep_ms(250);
  close(b); /* 最后一个描述符：flock 放掉，子进程拿到 */
  CHECK(child_status(c) == 0, "flock child");
  close(a);
  close(p[0]);
  close(p[1]);
  errno = 0;
  CHECK(flock(12345, LOCK_EX) == -1 && errno == EBADF, "flock EBADF");
}

static void all(const char *dir) {
  char f[512];
  snprintf(f, sizeof f, "%s/posix.lk", dir);
  posix_locks(f);
  snprintf(f, sizeof f, "%s/ofd.lk", dir);
  ofd_locks(f);
  snprintf(f, sizeof f, "%s/flock.lk", dir);
  flocks(f);
}

static int lock_kind(int fd, const char *kind, int on) {
  if (strcmp(kind, "flock") == 0) return flock(fd, on ? LOCK_EX : LOCK_UN);
  int cmd = strcmp(kind, "ofd") == 0 ? F_OFD_SETLKW : F_SETLKW;
  return lk(fd, cmd, on ? F_WRLCK : F_UNLCK, 0, 0);
}

static int counter(const char *file, const char *kind, int procs, int iters) {
  int fd0 = open(file, O_RDWR | O_CREAT, 0666);
  CHECK(fd0 >= 0, "open %s", file);
  close(fd0);
  for (int k = 0; k < procs; k++) {
    if (fork() == 0) {
      /* 每个进程自己打开：ofd、flock 的主人各是各的 */
      int fd = open(file, O_RDWR);
      CHECK(fd >= 0, "open");
      for (int i = 0; i < iters; i++) {
        CHECK(lock_kind(fd, kind, 1) == 0, "lock %s", kind);
        char buf[32] = {0};
        CHECK(pread(fd, buf, sizeof buf - 1, 0) >= 0, "pread");
        long v = atol(buf);
        for (int y = 0; y < 3; y++) sched_yield();
        int n = snprintf(buf, sizeof buf, "%ld\n", v + 1);
        CHECK(ftruncate(fd, 0) == 0 && pwrite(fd, buf, n, 0) == n, "pwrite");
        fsync(fd);
        CHECK(lock_kind(fd, kind, 0) == 0, "unlock %s", kind);
      }
      _exit(0);
    }
  }
  int bad = 0;
  for (int k = 0; k < procs; k++) {
    int st;
    wait(&st);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) bad++;
  }
  CHECK(bad == 0, "%d workers failed", bad);
  printf("counter: %s %d x %d done\n", kind, procs, iters);
  return 0;
}

static struct stat st_of(const char *p) {
  struct stat st;
  CHECK(stat(p, &st) == 0, "stat %s", p);
  return st;
}
static void read_all(const char *p) {
  char buf[64];
  int fd = open(p, O_RDONLY);
  CHECK(fd >= 0, "open %s", p);
  CHECK(read(fd, buf, sizeof buf) >= 0, "read");
  close(fd);
}
static void set_times(const char *p, long at, long mt) {
  struct timespec ts[2] = {{at, 0}, {mt, 0}};
  CHECK(utimensat(AT_FDCWD, p, ts, 0) == 0, "utimensat %s %ld %ld", p, at, mt);
}

static int times_test(const char *dir) {
  char f[512];
  snprintf(f, sizeof f, "%s/times.txt", dir);
  unlink(f);
  long t0 = time(0);
  int fd = open(f, O_WRONLY | O_CREAT, 0644);
  CHECK(fd >= 0 && write(fd, "hello", 5) == 5, "create");
  close(fd);
  struct stat st = st_of(f);
  CHECK(st.st_atime >= t0 - 2 && st.st_mtime >= t0 - 2 && st.st_ctime >= t0 - 2,
        "new file times %ld %ld %ld (t0 %ld)", (long)st.st_atime, (long)st.st_mtime, (long)st.st_ctime, t0);
  /* utimensat 设的时间读得回来，ctime 是现在 */
  set_times(f, 1000000, 2000000);
  st = st_of(f);
  CHECK(st.st_atime == 1000000 && st.st_mtime == 2000000, "utimensat: atime %ld mtime %ld", (long)st.st_atime,
        (long)st.st_mtime);
  CHECK(st.st_ctime >= t0 - 2, "ctime after utimensat %ld", (long)st.st_ctime);
  /* relatime：atime 不比 mtime 新，读一下就更新 */
  read_all(f);
  st = st_of(f);
  CHECK(st.st_atime >= t0 - 2, "relatime: read updates an atime older than mtime (atime %ld)", (long)st.st_atime);
  /* 比 mtime、ctime 都新、不到一天：读了不变（utimensat 把 ctime 设成现在，所以 atime 设在那之后） */
  long now = time(0);
  set_times(f, now + 100, now - 200);
  read_all(f);
  st = st_of(f);
  CHECK(st.st_atime == now + 100, "relatime: a fresh atime stays (atime %ld, expected %ld)", (long)st.st_atime,
        now + 100);
  /* 一天以前的：读了更新 */
  set_times(f, now - 2 * 86400, now - 3 * 86400);
  read_all(f);
  st = st_of(f);
  CHECK(st.st_atime >= now - 2 && st.st_mtime == now - 3 * 86400, "relatime: day-old atime updated (%ld, mtime %ld)",
        (long)st.st_atime, (long)st.st_mtime);
  /* UTIME_OMIT / UTIME_NOW */
  struct timespec ts[2] = {{0, UTIME_OMIT}, {12345, 0}};
  long before = st.st_atime;
  CHECK(utimensat(AT_FDCWD, f, ts, 0) == 0, "UTIME_OMIT");
  st = st_of(f);
  CHECK(st.st_atime == before && st.st_mtime == 12345, "UTIME_OMIT keeps atime %ld, mtime %ld", (long)st.st_atime,
        (long)st.st_mtime);
  struct timespec ts2[2] = {{0, UTIME_NOW}, {0, UTIME_OMIT}};
  set_times(f, 5, 12345);
  CHECK(utimensat(AT_FDCWD, f, ts2, 0) == 0, "UTIME_NOW");
  st = st_of(f);
  CHECK(st.st_atime >= now - 2 && st.st_mtime == 12345, "UTIME_NOW atime %ld", (long)st.st_atime);
  /* futimens（描述符）、utimes（NULL：现在） */
  fd = open(f, O_RDONLY);
  struct timespec ts3[2] = {{777, 0}, {888, 0}};
  CHECK(futimens(fd, ts3) == 0, "futimens");
  close(fd);
  st = st_of(f);
  CHECK(st.st_atime == 777 && st.st_mtime == 888, "futimens %ld %ld", (long)st.st_atime, (long)st.st_mtime);
  CHECK(utimes(f, 0) == 0, "utimes NULL");
  st = st_of(f);
  CHECK(st.st_atime >= now - 2 && st.st_mtime >= now - 2, "utimes NULL sets now");
  /* 写文件改 mtime 和 ctime */
  set_times(f, 100, 100);
  fd = open(f, O_WRONLY | O_APPEND);
  CHECK(write(fd, "!", 1) == 1, "append");
  close(fd);
  st = st_of(f);
  CHECK(st.st_mtime >= now - 2 && st.st_ctime >= now - 2, "write updates mtime/ctime");
  /* 容器的内存文件系统：mtime 能设 */
  fd = open("/tmp/times.txt", O_WRONLY | O_CREAT, 0644);
  close(fd);
  set_times("/tmp/times.txt", 4242, 4343);
  st = st_of("/tmp/times.txt");
  CHECK(st.st_mtime == 4343, "/tmp mtime %ld", (long)st.st_mtime);
  errno = 0;
  CHECK(utimensat(AT_FDCWD, "/tmp/nonexistent", ts3, 0) == -1 && errno == ENOENT, "ENOENT");
  printf("times: %d checks ok\n", checks);
  return 0;
}

static long dirty_kb(void) {
  char buf[4096] = {0};
  int fd = open("/proc/meminfo", O_RDONLY);
  CHECK(fd >= 0, "open /proc/meminfo");
  CHECK(read(fd, buf, sizeof buf - 1) > 0, "read meminfo");
  close(fd);
  char *p = strstr(buf, "Dirty:");
  CHECK(p != 0, "no Dirty in /proc/meminfo: %s", buf);
  return atol(p + 6);
}

static int wb_test(const char *file) {
  enum { BLK = 4096, N = 768 };
  static char blk[BLK], back[BLK];
  int fd = open(file, O_RDWR | O_CREAT | O_TRUNC, 0644);
  CHECK(fd >= 0, "open %s", file);
  long t0 = now_ms();
  for (int i = 0; i < N; i++) {
    memset(blk, 'a' + i % 26, BLK);
    snprintf(blk, 16, "blk %06d", i);
    CHECK(write(fd, blk, BLK) == BLK, "write %d", i);
  }
  long tw = now_ms() - t0;
  long d0 = dirty_kb();
  CHECK(d0 >= N * 4 / 2, "Dirty %ld kB after writing %d KiB without fsync", d0, N * 4);
  struct stat st;
  CHECK(fstat(fd, &st) == 0 && st.st_size == (off_t)N * BLK, "size %ld", (long)st.st_size);
  for (int i = 0; i < N; i += 37) {
    CHECK(pread(fd, back, BLK, (off_t)i * BLK) == BLK, "pread %d", i);
    char want[16];
    snprintf(want, 16, "blk %06d", i);
    CHECK(memcmp(back, want, 10) == 0 && back[BLK - 1] == 'a' + i % 26, "block %d reads back", i);
  }
  t0 = now_ms();
  CHECK(fsync(fd) == 0, "fsync");
  long tf = now_ms() - t0;
  long d1 = dirty_kb();
  CHECK(d1 < d0 / 2, "Dirty after fsync %ld kB (before %ld)", d1, d0);
  /* 两个描述符交替追加 */
  int a = open(file, O_WRONLY | O_APPEND), b = open(file, O_WRONLY | O_APPEND);
  CHECK(a >= 0 && b >= 0, "open append");
  for (int i = 0; i < 10; i++) CHECK(write(i % 2 ? b : a, i % 2 ? "B" : "A", 1) == 1, "append");
  close(a);
  close(b);
  char tail[11] = {0};
  CHECK(pread(fd, tail, 10, (off_t)N * BLK) == 10 && strcmp(tail, "ABABABABAB") == 0, "appends: %s", tail);
  /* ftruncate：截短、加长 */
  CHECK(ftruncate(fd, 5) == 0, "ftruncate 5");
  CHECK(fstat(fd, &st) == 0 && st.st_size == 5, "size after truncate %ld", (long)st.st_size);
  CHECK(ftruncate(fd, 10000) == 0, "ftruncate 10000");
  char z[10000];
  CHECK(pread(fd, z, sizeof z, 0) == 10000 && memcmp(z, "blk 0", 5) == 0, "extended read");
  int zeros = 1;
  for (int i = 5; i < 10000; i++) zeros &= z[i] == 0;
  CHECK(zeros, "extended part reads as zeros");
  CHECK(truncate(file, 0) == 0, "truncate by path");
  close(fd);
  CHECK(st_of(file).st_size == 0, "size 0");
  printf("wb: %d checks ok, wrote %d KiB in %ld ms, fsync %ld ms, Dirty %ld kB before fsync, %ld kB after\n", checks,
         N * 4, tw, tf, d0, d1);
  return 0;
}

int main(int argc, char **argv) {
  setvbuf(stdout, 0, _IOLBF, 0);
  if (argc >= 3 && strcmp(argv[1], "locks") == 0) {
    all(argv[2]);
    all("/tmp");
    /* 卷上同一个文件的两个名字（硬链接）：锁是同一把 */
    char a[512], b[512];
    snprintf(a, sizeof a, "%s/hl-a", argv[2]);
    snprintf(b, sizeof b, "%s/hl-b", argv[2]);
    unlink(a);
    unlink(b);
    int fa = open(a, O_RDWR | O_CREAT, 0644);
    CHECK(fa >= 0 && link(a, b) == 0, "link");
    int fb = open(b, O_RDWR);
    CHECK(lk(fa, F_OFD_SETLK, F_WRLCK, 0, 0) == 0, "lock through name a");
    errno = 0;
    CHECK(lk(fb, F_OFD_SETLK, F_WRLCK, 0, 0) == -1 && errno == EAGAIN, "conflict through hard link b");
    /* /proc/locks 看得到这把 OFD 锁 */
    char buf[4096] = {0};
    int pl = open("/proc/locks", O_RDONLY);
    CHECK(pl >= 0, "open /proc/locks");
    int n = read(pl, buf, sizeof buf - 1);
    CHECK(n > 0 && strstr(buf, "OFDLCK ADVISORY  WRITE -1"), "/proc/locks: %s", buf);
    close(pl);
    close(fa);
    close(fb);
    printf("locks: %d checks ok\n", checks);
    return 0;
  }
  if (argc >= 3 && strcmp(argv[1], "times") == 0) return times_test(argv[2]);
  if (argc >= 3 && strcmp(argv[1], "wb") == 0) return wb_test(argv[2]);
  if (argc >= 6 && strcmp(argv[1], "counter") == 0)
    return counter(argv[2], argv[3], atoi(argv[4]), atoi(argv[5]));
  if (argc >= 5 && strcmp(argv[1], "hold") == 0) {
    int fd = open(argv[2], O_RDWR | O_CREAT, 0666);
    CHECK(fd >= 0 && lk(fd, F_SETLK, F_WRLCK, 0, 0) == 0, "hold lock");
    int m = open(argv[3], O_WRONLY | O_CREAT, 0666);
    CHECK(m >= 0, "mark");
    close(m);
    sleep_ms(atol(argv[4]));
    printf("hold: released\n");
    return 0;
  }
  if (argc >= 4 && strcmp(argv[1], "probe") == 0) {
    while (access(argv[3], F_OK) != 0) sleep_ms(20);
    int fd = open(argv[2], O_RDWR);
    CHECK(fd >= 0, "open");
    errno = 0;
    CHECK(lk(fd, F_SETLK, F_RDLCK, 0, 0) == -1 && errno == EAGAIN, "other pod's lock blocks F_SETLK");
    struct flock g = getlk(fd, F_GETLK, F_RDLCK, 0, 0);
    CHECK(g.l_type == F_WRLCK && g.l_pid == 0, "F_GETLK across pods: type %d pid %d", g.l_type, g.l_pid);
    long t0 = now_ms();
    CHECK(lk(fd, F_SETLKW, F_WRLCK, 0, 0) == 0, "F_SETLKW across pods");
    printf("probe: blocked ok, waited %ld ms\n", now_ms() - t0);
    return 0;
  }
  printf("usage: fstest locks DIR | counter FILE KIND PROCS ITERS | hold FILE MARK MS | probe FILE MARK\n");
  return 2;
}
