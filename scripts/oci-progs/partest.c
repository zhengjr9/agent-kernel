/* linux-par-test.sh 用的并行测试（glibc）：gcc -O2 -pthread -static-pie partest.c
 *   partest run MS DIR NAME N [THREADS]
 *       在 DIR（几个 Pod 共用的 hostPath 卷）里建 NAME、等到 DIR 里有 N 个文件（几个 Pod 一起开始），
 *       然后跑 MS 毫秒：每一轮算一会儿（xorshift），再做一串系统调用（getppid、getuid、管道写一个字节再读回来、
 *       每 32 轮 mmap 16 页、每页写一下（按需分页的缺页）、munmap，每 1024 轮 fork 一次：子进程改父进程的
 *       一块缓冲区（写时复制的缺页）再退出，父进程 waitpid、检查自己的那份没变）。
 *       THREADS > 1 时另起几个线程跑同样的循环，所有线程每 64 轮用一把互斥锁加一个共享计数、
 *       在条件变量上轮流等（futex 的 WAIT / WAKE 跨 CPU），最后检查计数对得上。
 *       每 100 毫秒记一次进度（CLOCK_REALTIME 的毫秒、做完的轮数），最后打出来：
 *       partest: NAME ITERS iterations, SYS syscalls, FAULTS faults in MS ms (start S end E)
 *       samples: t:count ...（t 是从开始算的毫秒）
 *   partest io FILES DIR NAME N
 *       同样建 NAME、等齐 N 个 Pod，然后在 DIR 里写 FILES 个 16 KiB 的文件（每个写完 fsync）、全部读回来比较：
 *       partest-io: NAME FILES files ok in MS ms (start S end E)
 *   partest intra MS WORKERS threads|procs
 *       一个 Pod 里的几个线程（threads）或者几个进程（procs，fork 出来的）同时跑 MS 毫秒：每一轮算一会儿，
 *       再做一串只碰自己的系统调用（getppid、getuid、clock_gettime 走 syscall 不走 vDSO、每 16 轮一个没人等的
 *       私有 futex WAKE），每 4 轮碰一页还没碰过的匿名内存（按需分页的缺页；16 MiB 用完了 munmap 再 mmap 一块）。
 *       每个 worker 每 100 毫秒记一次进度，最后各打一行：
 *       intra: worker K ITERS iterations, FAULTS faults (start S end E) samples: t:count ...
 *       （S、E 是 CLOCK_REALTIME 的毫秒）。线程那种另外用一把互斥锁加一个共享计数（每 256 轮），最后对一下数。
 *   partest fileio MS WORKERS threads|procs
 *       和 intra 一样几个线程或者几个 fork 出来的进程同时跑 MS 毫秒，每一轮做一串文件和管道的系统调用：
 *       往自己的管道写 64 字节再读回来比较、在自己的 AF_UNIX socketpair 上 write / read 或者 sendto / recvfrom 一下、
 *       在容器的 /tmp 里自己的文件上 pwrite / pread 一块再比较、lseek、mprotect（只读 / 读写来回换）、brk（进程的堆
 *       长一页再缩回去）、
 *       fstat、dup 再 close、fcntl(F_GETFL)、每 8 轮 writev / readv 一次、每 64 轮建一对新管道再关掉；
 *       两个 worker 时每 512 轮在一对共用的管道上互相传一个计数（阻塞的读：对方写了才醒），检查收到的计数是连续的。每个 worker 打一行：fileio: worker K ITERS iterations, XCH exchanges (start S end E) samples: … */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <dirent.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define CHECK(c, ...) do { if (!(c)) { printf("FAIL " __VA_ARGS__); printf(" (errno %d)\n", errno); fflush(stdout); exit(1); } } while (0)

static long now_ms(clockid_t c) {
  struct timespec t;
  clock_gettime(c, &t);
  return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static int count_files(const char *dir) {
  DIR *d = opendir(dir);
  if (!d) return 0;
  int n = 0;
  struct dirent *e;
  while ((e = readdir(d))) if (e->d_name[0] != '.') n++;
  closedir(d);
  return n;
}

static long run_ms;
static long t_end;
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
static long shared_count, turn;
static int nthreads = 1;

struct res { long iters, sys, faults, adds; unsigned long sum; };

#define NSAMP 600
static long samp_t[NSAMP], samp_c[NSAMP];
static int nsamp;

static void loop(int id, struct res *r, int record, long t0) {
  int pfd[2];
  CHECK(pipe(pfd) == 0, "pipe");
  unsigned long x = 0x9e3779b97f4a7c15ul ^ (unsigned long)id;
  char *keep = malloc(65536);
  CHECK(keep, "malloc");
  memset(keep, 'p', 65536);
  long next_samp = 0;
  for (long i = 0;; i++) {
    if ((i & 15) == 0) {
      long t = now_ms(CLOCK_MONOTONIC);
      if (t >= t_end) break;
      if (record && t - t0 >= next_samp && nsamp < NSAMP) {
        samp_t[nsamp] = t - t0;
        samp_c[nsamp++] = i;
        next_samp += 100;
      }
    }
    for (int k = 0; k < 300; k++) {
      x ^= x << 13; x ^= x >> 7; x ^= x << 17;
    }
    r->sum += x;
    r->sum += syscall(SYS_getppid);
    r->sum += syscall(SYS_getuid);
    char c = (char)x;
    CHECK(write(pfd[1], &c, 1) == 1, "pipe write");
    char d;
    CHECK(read(pfd[0], &d, 1) == 1 && d == c, "pipe read");
    r->sys += 4;
    if ((i & 31) == 0) {
      char *m = mmap(0, 16 * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
      CHECK(m != MAP_FAILED, "mmap");
      for (int p = 0; p < 16; p++) m[p * 4096] = (char)(i + p);
      for (int p = 0; p < 16; p++) CHECK(m[p * 4096] == (char)(i + p), "mmap page %d", p);
      CHECK(munmap(m, 16 * 4096) == 0, "munmap");
      r->sys += 2;
      r->faults += 16;
    }
    if ((i & 1023) == 512 && id == 0) {
      pid_t pid = fork();
      CHECK(pid >= 0, "fork");
      if (pid == 0) {
        for (int p = 0; p < 16; p++) keep[p * 4096] = 'c';
        _exit(keep[0] == 'c' ? 0 : 3);
      }
      int st;
      CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0, "child status %d", st);
      for (int p = 0; p < 16; p++) CHECK(keep[p * 4096] == 'p', "copy-on-write: the child's write leaked");
      r->sys += 2;
      r->faults += 16;
    }
    if (nthreads > 1 && (i & 63) == 0) {
      // 线程轮流：轮到自己时加一，叫醒下一个；最多等 2 毫秒（别的线程可能已经跑完了）
      pthread_mutex_lock(&mu);
      shared_count++;
      r->adds++;
      if (turn % nthreads == id) {
        turn++;
        pthread_cond_broadcast(&cv);
      } else {
        struct timespec ts;
        clock_gettime(CLOCK_REALTIME, &ts);
        ts.tv_nsec += 2000000;
        if (ts.tv_nsec >= 1000000000) { ts.tv_sec++; ts.tv_nsec -= 1000000000; }
        pthread_cond_timedwait(&cv, &mu, &ts);
      }
      pthread_mutex_unlock(&mu);
    }
    r->iters = i + 1;
  }
  close(pfd[0]);
  close(pfd[1]);
  free(keep);
}

struct targ { int id; struct res r; long t0; };

static void *thr(void *a) {
  struct targ *t = a;
  loop(t->id, &t->r, 0, t->t0);
  return 0;
}

/* 盘的读写：每个文件 16 KiB，内容由名字和序号决定 */
static void fill(char *b, const char *name, int i) {
  unsigned long x = 0x2545f4914f6cdd1dul ^ ((unsigned long)i * 0x9e3779b97f4a7c15ul) ^ (unsigned long)name[0];
  for (int k = 0; k < 16384; k++) {
    x ^= x << 13; x ^= x >> 7; x ^= x << 17;
    b[k] = (char)x;
  }
}

static int io_main(const char *dir, const char *name, int files, long rt0, long t0) {
  static char want[16384], got[16384];
  char path[512];
  for (int i = 0; i < files; i++) {
    snprintf(path, sizeof path, "%s/%s-io-%d", dir, name, i);
    fill(want, name, i);
    int fd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0644);
    CHECK(fd >= 0, "create %s", path);
    CHECK(write(fd, want, sizeof want) == (ssize_t)sizeof want, "write %s", path);
    CHECK(fsync(fd) == 0, "fsync %s", path);
    close(fd);
  }
  int ok = 0;
  for (int i = 0; i < files; i++) {
    snprintf(path, sizeof path, "%s/%s-io-%d", dir, name, i);
    fill(want, name, i);
    int fd = open(path, O_RDONLY);
    CHECK(fd >= 0, "open %s", path);
    ssize_t n = 0, r;
    while (n < (ssize_t)sizeof got && (r = read(fd, got + n, sizeof got - n)) > 0) n += r;
    close(fd);
    if (n == (ssize_t)sizeof got && memcmp(got, want, sizeof got) == 0) ok++;
  }
  long t1 = now_ms(CLOCK_MONOTONIC);
  printf("partest-io: %s %d files ok of %d in %ld ms (start %ld end %ld)\n", name, ok, files, t1 - t0, rt0,
         rt0 + (t1 - t0));
  return ok == files ? 0 : 1;
}

/* ---- intra：一个 Pod 里几个线程 / 进程同时做快路径的系统调用和缺页 ---- */
#define REGION (16L << 20)
static long intra_shared;
static pthread_mutex_t intra_mu = PTHREAD_MUTEX_INITIALIZER;

struct iarg { int id; long t0, rt0, ms, iters, faults, adds; };

static void intra_loop(struct iarg *a) {
  unsigned long x = 0x9e3779b97f4a7c15ul ^ (unsigned long)(a->id + 1);
  long st[NSAMP], sc[NSAMP];
  int ns = 0;
  long next = 0, sum = 0;
  int futex_word = 0;
  char *m = mmap(0, REGION, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(m != MAP_FAILED, "mmap");
  long off = 0;
  long t_stop = a->t0 + a->ms;
  long i;
  for (i = 0;; i++) {
    if ((i & 15) == 0) {
      long t = now_ms(CLOCK_MONOTONIC);
      if (t >= t_stop) break;
      if (t - a->t0 >= next && ns < NSAMP) {
        st[ns] = t - a->t0;
        sc[ns++] = i;
        next += 100;
      }
      syscall(SYS_futex, &futex_word, 1 | 128 /* FUTEX_WAKE_PRIVATE */, 1, 0, 0, 0);
    }
    for (int k = 0; k < 300; k++) {
      x ^= x << 13; x ^= x >> 7; x ^= x << 17;
    }
    sum += (long)x;
    sum += syscall(SYS_getppid);
    sum += syscall(SYS_getuid);
    struct timespec ts;
    syscall(SYS_clock_gettime, CLOCK_MONOTONIC, &ts);
    sum += ts.tv_nsec;
    if ((i & 3) == 0) {
      if (off >= REGION) {
        CHECK(munmap(m, REGION) == 0, "munmap");
        m = mmap(0, REGION, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        CHECK(m != MAP_FAILED, "mmap again");
        off = 0;
      }
      m[off] = (char)i;
      CHECK(m[off] == (char)i, "page %ld", off);
      off += 4096;
      a->faults++;
    }
    if (a->adds >= 0 && (i & 255) == 0) {
      pthread_mutex_lock(&intra_mu);
      intra_shared++;
      pthread_mutex_unlock(&intra_mu);
      a->adds++;
    }
  }
  a->iters = i;
  long t1 = now_ms(CLOCK_MONOTONIC);
  char line[NSAMP * 16 + 256];
  int n = snprintf(line, sizeof line, "intra: worker %d %ld iterations, %ld faults (start %ld end %ld) samples:", a->id, i,
                   a->faults, a->rt0, a->rt0 + (t1 - a->t0));
  for (int k = 0; k < ns && n < (int)sizeof line - 32; k++) n += snprintf(line + n, sizeof line - n, " %ld:%ld", st[k], sc[k]);
  printf("%s (sum %lx)\n", line, (unsigned long)sum & 0xff);
}

static void *intra_thr(void *p) {
  intra_loop(p);
  return 0;
}

static int intra_main(long ms, int workers, int procs) {
  if (workers < 1 || workers > 8) workers = 1;
  long rt0 = now_ms(CLOCK_REALTIME);
  long t0 = now_ms(CLOCK_MONOTONIC);
  struct iarg as[8];
  memset(as, 0, sizeof as);
  for (int k = 0; k < workers; k++) {
    as[k].id = k;
    as[k].t0 = t0;
    as[k].rt0 = rt0;
    as[k].ms = ms;
    as[k].adds = procs ? -1 : 0;
  }
  if (procs) {
    pid_t pids[8];
    for (int k = 0; k < workers; k++) {
      pids[k] = fork();
      CHECK(pids[k] >= 0, "fork");
      if (pids[k] == 0) {
        intra_loop(&as[k]);
        fflush(stdout);
        _exit(0);
      }
    }
    for (int k = 0; k < workers; k++) {
      int st;
      CHECK(waitpid(pids[k], &st, 0) == pids[k] && WIFEXITED(st) && WEXITSTATUS(st) == 0, "worker %d status %d", k, st);
    }
    printf("intra: %d processes done\n", workers);
    return 0;
  }
  pthread_t th[8];
  for (int k = 1; k < workers; k++) CHECK(pthread_create(&th[k], 0, intra_thr, &as[k]) == 0, "pthread_create");
  intra_loop(&as[0]);
  long adds = as[0].adds;
  for (int k = 1; k < workers; k++) {
    CHECK(pthread_join(th[k], 0) == 0, "pthread_join");
    adds += as[k].adds;
  }
  CHECK(intra_shared == adds, "shared counter %ld, expected %ld", intra_shared, adds);
  printf("intra: %d threads done, counter %ld\n", workers, intra_shared);
  return 0;
}

/* fileio：每个 worker 的管道、文件，和相邻 worker 之间的交换管道（ring[k] 是 k 写给 k+1 的） */
static int ring[8][2];
static int nfio = 1;

static void fileio_loop(struct iarg *a) {
  long st[NSAMP], sc[NSAMP];
  int ns = 0;
  long next = 0;
  int p[2], sp[2];
  CHECK(pipe(p) == 0, "pipe");
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sp) == 0, "socketpair");
  char path[64];
  snprintf(path, sizeof path, "/tmp/fileio-%d-%d", a->id, (int)getpid());
  int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
  CHECK(fd >= 0, "open %s", path);
  char buf[512], back[512];
  char *pg = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(pg != MAP_FAILED, "mmap");
  long t_stop = a->t0 + a->ms;
  long i, xch = 0, expect = 0;
  int me = a->id, peer_in = (me + nfio - 1) % nfio;
  const long STOP = 1L << 62;
  for (i = 0;; i++) {
    /* 每 512 轮看一次时间、和另一个 worker 交换一次：交换是一次跨 CPU 的叫醒（对方可能在睡，IPI 叫醒空闲的
       CPU），嵌套虚拟化的 Intel 机器上一次要一两毫秒，太密了量到的是叫醒的代价而不是系统调用的并行 */
    if ((i & 511) == 0) {
      long t = now_ms(CLOCK_MONOTONIC);
      int done = t >= t_stop;
      if (nfio > 1 && i > 0) {
        /* 把计数传给另一个 worker，从它那里收一个（阻塞地读：对方还没写时睡下）；谁的时间到了就带上停的标记，
           两边在同一次交换以后一起停，不会有一边等不到 */
        long v = xch | (done ? STOP : 0);
        CHECK(write(ring[me][1], &v, sizeof v) == sizeof v, "ring write");
        long got;
        CHECK(read(ring[peer_in][0], &got, sizeof got) == sizeof got, "ring read");
        CHECK((got & ~STOP) == expect, "worker %d got %ld from the ring, expected %ld", me, got & ~STOP, expect);
        expect++;
        xch++;
        done |= (got & STOP) != 0;
      }
      if (done) break;
      if (t - a->t0 >= next && ns < NSAMP) {
        st[ns] = t - a->t0;
        sc[ns++] = i;
        next += 100;
      }
    }
    memset(buf, 'a' + (i % 26), 64);
    memcpy(buf, &i, sizeof i);
    CHECK(write(p[1], buf, 64) == 64, "pipe write");
    CHECK(read(p[0], back, 64) == 64 && memcmp(buf, back, 64) == 0, "pipe read");
    if ((i & 1) == 0) {
      CHECK(write(sp[0], buf, 64) == 64, "unix write");
      CHECK(read(sp[1], back, 64) == 64 && memcmp(buf, back, 64) == 0, "unix read");
    } else {
      CHECK(sendto(sp[1], buf, 48, 0, 0, 0) == 48, "unix sendto");
      CHECK(recvfrom(sp[0], back, 48, 0, 0, 0) == 48 && memcmp(buf, back, 48) == 0, "unix recvfrom");
    }
    off_t off = (i % 16) * 512;
    CHECK(pwrite(fd, buf, 512, off) == 512, "pwrite");
    CHECK(pread(fd, back, 512, off) == 512 && memcmp(buf, back, 512) == 0, "pread");
    CHECK(lseek(fd, 0, SEEK_END) == 16 * 512 || i < 15, "lseek");
    struct stat sb;
    CHECK(fstat(fd, &sb) == 0 && sb.st_size >= 512, "fstat");
    int d = dup(fd);
    CHECK(d >= 0 && close(d) == 0, "dup/close");
    CHECK((fcntl(p[0], F_GETFL) & O_ACCMODE) == O_RDONLY, "fcntl");
    if ((i & 7) == 0) {
      struct iovec iw[2] = {{buf, 32}, {buf + 32, 32}}, ir[2] = {{back, 40}, {back + 40, 24}};
      CHECK(writev(p[1], iw, 2) == 64, "writev");
      CHECK(readv(p[0], ir, 2) == 64 && memcmp(buf, back, 64) == 0, "readv");
    }
    if ((i & 63) == 0) {
      int q[2];
      CHECK(pipe2(q, O_CLOEXEC) == 0 && close(q[0]) == 0 && close(q[1]) == 0, "pipe2");
    }
    /* mprotect 在只读和读写之间来回换、写得进去；brk：进程各自的堆往上长一页、写一下、再缩回去
       （线程共用一个堆，只问一下现在的位置） */
    /* 每 512 轮一次：线程共用地址空间，收权限（读写→只读）要让跑着另一个线程的 CPU 刷 TLB（IPI 来回），
       在嵌套虚拟化的 Intel 机器上一次要几十到几百微秒；这一项量的是文件、管道、socket 的并行，不是 TLB 击落 */
    if ((i & 511) == 256) {
      int rw = (i & 512) != 0;
      CHECK(mprotect(pg, 4096, rw ? PROT_READ | PROT_WRITE : PROT_READ) == 0, "mprotect");
      if (rw) pg[i % 4096] = (char)i;
    }
    if ((i & 31) == 0) {
      char *cur = (char *)syscall(SYS_brk, 0);
      if (a->adds < 0) {
        CHECK((char *)syscall(SYS_brk, cur + 4096) == cur + 4096, "brk grow");
        cur[100] = 1;
        CHECK((char *)syscall(SYS_brk, cur) == cur, "brk shrink");
      }
    }
  }
  a->iters = i;
  close(fd);
  unlink(path);
  close(p[0]);
  close(p[1]);
  close(sp[0]);
  close(sp[1]);
  long t1 = now_ms(CLOCK_MONOTONIC);
  char line[NSAMP * 16 + 256];
  int n = snprintf(line, sizeof line, "fileio: worker %d %ld iterations, %ld exchanges (start %ld end %ld) samples:", a->id,
                   i, xch, a->rt0, a->rt0 + (t1 - a->t0));
  for (int k = 0; k < ns && n < (int)sizeof line - 32; k++) n += snprintf(line + n, sizeof line - n, " %ld:%ld", st[k], sc[k]);
  printf("%s\n", line);
}

static void *fileio_thr(void *p) {
  fileio_loop(p);
  return 0;
}

static int fileio_main(long ms, int workers, int procs) {
  if (workers < 1 || workers > 2) workers = 1;
  nfio = workers;
  for (int k = 0; k < workers; k++) CHECK(pipe(ring[k]) == 0, "ring pipe");
  long rt0 = now_ms(CLOCK_REALTIME);
  long t0 = now_ms(CLOCK_MONOTONIC);
  struct iarg as[8];
  memset(as, 0, sizeof as);
  for (int k = 0; k < workers; k++) {
    as[k].id = k;
    as[k].t0 = t0;
    as[k].rt0 = rt0;
    as[k].ms = ms;
    /* adds < 0：这个 worker 是单独的进程（可以动自己的堆） */
    as[k].adds = procs ? -1 : 0;
  }
  if (procs) {
    pid_t pids[8];
    for (int k = 0; k < workers; k++) {
      pids[k] = fork();
      CHECK(pids[k] >= 0, "fork");
      if (pids[k] == 0) {
        fileio_loop(&as[k]);
        fflush(stdout);
        _exit(0);
      }
    }
    for (int k = 0; k < workers; k++) {
      int st;
      CHECK(waitpid(pids[k], &st, 0) == pids[k] && WIFEXITED(st) && WEXITSTATUS(st) == 0, "worker %d status %d", k, st);
    }
    printf("fileio: %d processes done\n", workers);
    return 0;
  }
  pthread_t th[8];
  for (int k = 1; k < workers; k++) CHECK(pthread_create(&th[k], 0, fileio_thr, &as[k]) == 0, "pthread_create");
  fileio_loop(&as[0]);
  for (int k = 1; k < workers; k++) CHECK(pthread_join(th[k], 0) == 0, "pthread_join");
  printf("fileio: %d threads done\n", workers);
  return 0;
}

int main(int argc, char **argv) {
  setvbuf(stdout, 0, _IOLBF, 0);
  if (argc >= 5 && strcmp(argv[1], "fileio") == 0)
    return fileio_main(atol(argv[2]), atoi(argv[3]), strcmp(argv[4], "procs") == 0);
  if (argc >= 5 && strcmp(argv[1], "intra") == 0)
    return intra_main(atol(argv[2]), atoi(argv[3]), strcmp(argv[4], "procs") == 0);
  int io = argc >= 6 && strcmp(argv[1], "io") == 0;
  if (argc < 6 || (!io && strcmp(argv[1], "run") != 0)) {
    printf("usage: partest run MS DIR NAME N [THREADS] | partest io FILES DIR NAME N\n");
    return 2;
  }
  run_ms = atol(argv[2]);
  const char *dir = argv[3], *name = argv[4];
  int want = atoi(argv[5]);
  if (argc > 6) nthreads = atoi(argv[6]);
  if (nthreads < 1 || nthreads > 8) nthreads = 1;
  // DIR 是几个 Pod 共用的：谁先来谁建
  CHECK(mkdir(dir, 0777) == 0 || errno == EEXIST, "mkdir %s", dir);
  char path[512];
  snprintf(path, sizeof path, "%s/%s", dir, name);
  int fd = open(path, O_CREAT | O_WRONLY, 0644);
  CHECK(fd >= 0, "create %s", path);
  close(fd);
  long w0 = now_ms(CLOCK_MONOTONIC);
  while (count_files(dir) < want) {
    CHECK(now_ms(CLOCK_MONOTONIC) - w0 < 120000, "the other pods never showed up in %s", dir);
    struct timespec ts = {0, 5000000};
    nanosleep(&ts, 0);
  }
  long rt0 = now_ms(CLOCK_REALTIME);
  long t0 = now_ms(CLOCK_MONOTONIC);
  if (io) return io_main(dir, name, (int)run_ms, rt0, t0);
  t_end = t0 + run_ms;
  struct targ ts[8];
  pthread_t th[8];
  for (int k = 1; k < nthreads; k++) {
    memset(&ts[k], 0, sizeof ts[k]);
    ts[k].id = k;
    ts[k].t0 = t0;
    CHECK(pthread_create(&th[k], 0, thr, &ts[k]) == 0, "pthread_create");
  }
  struct res r;
  memset(&r, 0, sizeof r);
  loop(0, &r, 1, t0);
  long adds = r.adds;
  for (int k = 1; k < nthreads; k++) {
    CHECK(pthread_join(th[k], 0) == 0, "pthread_join");
    r.iters += ts[k].r.iters;
    r.sys += ts[k].r.sys;
    r.faults += ts[k].r.faults;
    adds += ts[k].r.adds;
    r.sum += ts[k].r.sum;
  }
  long t1 = now_ms(CLOCK_MONOTONIC);
  CHECK(shared_count == adds, "shared counter %ld, expected %ld", shared_count, adds);
  printf("partest: %s %ld iterations, %ld syscalls, %ld faults in %ld ms (start %ld end %ld, %d threads, counter %ld, sum %lx)\n",
         name, r.iters, r.sys, r.faults, t1 - t0, rt0, rt0 + (t1 - t0), nthreads, shared_count, r.sum & 0xfff);
  printf("samples:");
  for (int k = 0; k < nsamp; k++) printf(" %ld:%ld", samp_t[k], samp_c[k]);
  printf("\n");
  return 0;
}
