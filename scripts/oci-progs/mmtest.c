/* linux-kernel-test.sh 用的内存测试（glibc）：gcc -O2 -pthread -static-pie mmtest.c
 *   mmtest cow MiB     分配 MiB 大小的缓冲区写满，fork：子进程先读到父进程的内容，再改掉自己的那份，
 *                      父进程的内容不变；Pod 的 limits.memory 小于两份缓冲区时整个复制的 fork 会失败
 *   mmtest shared      MAP_SHARED|MAP_ANONYMOUS：fork 以后父子看到对方写的；/dev/zero 的共享映射也一样
 *   mmtest file PATH   MAP_SHARED 的文件映射：两个进程映射同一个文件，子进程写、父进程马上看到；
 *                      munmap 以后 read() 读到映射里写的；write() 写的映射里马上看到；MAP_PRIVATE 的看不到
 *   mmtest thrfork     有线程的进程 fork（父进程的页变成写时复制），之后线程结束、pthread_join 照样返回
 *   mmtest forkloop N  连着 fork N 次（每次子进程改一页就退出），看 fork 快不快
 *   mmtest pshared PATH  进程之间共享的 futex：MAP_SHARED|MAP_ANONYMOUS 和 PATH 的 MAP_SHARED 文件映射上各放一个
 *                      PTHREAD_PROCESS_SHARED 的互斥锁和条件变量，父子进程轮流加锁计数、在条件变量上互相等，
 *                      还有一个进程间的 sem_t
 *   mmtest sigbus PATH 文件映射里整页都在文件末尾以后的地方：读写是 SIGBUS（si_code BUS_ADRERR、si_addr 对），
 *                      最后一页里文件末尾以后的部分读到零；read() 读进那里是 EFAULT；ftruncate 变长以后能访问 */
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <semaphore.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define CHECK(c, ...) do { if (!(c)) { printf("FAIL " __VA_ARGS__); printf(" (errno %d)\n", errno); exit(1); } } while (0)

static long ms(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static int wait_ok(pid_t p) {
  int st;
  CHECK(waitpid(p, &st, 0) == p, "waitpid");
  return WIFEXITED(st) ? WEXITSTATUS(st) : 128 + WTERMSIG(st);
}

static int cow(int mib) {
  size_t n = (size_t)mib << 20;
  unsigned char *b = malloc(n);
  CHECK(b, "malloc %d MiB", mib);
  for (size_t i = 0; i < n; i++) b[i] = (unsigned char)(i * 7);
  long t0 = ms();
  int fds[2];
  CHECK(pipe(fds) == 0, "pipe");
  pid_t p = fork();
  CHECK(p >= 0, "fork with a %d MiB buffer", mib);
  if (p == 0) {
    long t1 = ms();
    for (size_t i = 0; i < n; i += 4096) CHECK(b[i] == (unsigned char)(i * 7), "child sees the parent's data");
    /* 改一半：一半的页被复制 */
    for (size_t i = 0; i < n / 2; i++) b[i] = 0xAA;
    for (size_t i = 0; i < n / 2; i += 4096) CHECK(b[i] == 0xAA, "child sees its own write");
    char c = 'x';
    CHECK(write(fds[1], &c, 1) == 1, "pipe write");
    printf("cow child: read the parent's %d MiB, rewrote half (fork returned in the child after %ld ms)\n", mib, t1 - t0);
    _exit(0);
  }
  char c;
  CHECK(read(fds[0], &c, 1) == 1, "pipe read");
  CHECK(wait_ok(p) == 0, "child status");
  for (size_t i = 0; i < n; i++)
    if (b[i] != (unsigned char)(i * 7)) { printf("FAIL parent's byte %zu changed to %d\n", i, b[i]); return 1; }
  /* 父进程自己写：页只剩它一个引用了 */
  memset(b, 0x55, n);
  CHECK(b[n - 1] == 0x55, "parent write");
  printf("cow: fork with %d MiB ok, the child's writes are private, parent intact\n", mib);
  return 0;
}

static int shared(void) {
  volatile int *s = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  CHECK(s != MAP_FAILED, "mmap shared anon");
  s[0] = 1;
  int z = open("/dev/zero", O_RDWR);
  CHECK(z >= 0, "open /dev/zero");
  volatile int *d = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, z, 0);
  CHECK(d != MAP_FAILED, "mmap /dev/zero shared");
  volatile int *priv = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  priv[0] = 5;
  pid_t p = fork();
  if (p == 0) {
    CHECK(s[0] == 1, "child sees 1");
    s[0] = 42;
    s[1024 + 7] = 99; /* 第二页：子进程第一次碰 */
    d[3] = 7;
    priv[0] = 6;
    while (s[2] != 1) usleep(1000);
    s[3] = s[2] + 1;
    _exit(0);
  }
  while (s[0] != 42) usleep(1000);
  s[2] = 1;
  CHECK(wait_ok(p) == 0, "child");
  CHECK(s[3] == 2 && s[1024 + 7] == 99, "both directions: %d %d", s[3], s[1024 + 7]);
  CHECK(d[3] == 7, "/dev/zero shared: %d", d[3]);
  CHECK(priv[0] == 5, "MAP_PRIVATE stays private: %d", priv[0]);
  printf("shared: MAP_SHARED|MAP_ANONYMOUS and /dev/zero are shared across fork both ways, MAP_PRIVATE is not\n");
  return 0;
}

static int file(const char *path) {
  int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
  CHECK(fd >= 0, "open %s", path);
  char buf[8192];
  memset(buf, 'a', sizeof buf);
  CHECK(write(fd, buf, sizeof buf) == (ssize_t)sizeof buf, "write");
  char *m = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  CHECK(m != MAP_FAILED, "mmap MAP_SHARED file");
  char *pv = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
  CHECK(pv != MAP_FAILED, "mmap MAP_PRIVATE file");
  /* 私有映射写过的页是自己的一份；没写过的页和 Linux 一样还是页缓存里的那页（看得到文件后来的修改） */
  pv[0] = 'p';
  pid_t p = fork();
  if (p == 0) {
    /* 子进程自己再映射一次（独立的 mmap，不是继承来的） */
    int f2 = open(path, O_RDWR);
    char *m2 = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, f2, 0);
    CHECK(m2 != MAP_FAILED, "child mmap");
    memcpy(m2 + 100, "written-by-child", 16);
    memcpy(m + 5000, "inherited-map", 13);
    CHECK(msync(m2, 8192, MS_SYNC) == 0, "msync");
    _exit(0);
  }
  CHECK(wait_ok(p) == 0, "child");
  CHECK(memcmp(m + 100, "written-by-child", 16) == 0, "parent's mapping sees the child's write: %.16s", m + 100);
  CHECK(memcmp(m + 5000, "inherited-map", 13) == 0, "inherited mapping");
  CHECK(pv[100] == 'a' && pv[0] == 'p', "MAP_PRIVATE copy (a written page) does not see it");
  CHECK(pv[4096 + 100] == 'a', "MAP_PRIVATE second page");
  memcpy(m + 200, "parent-wrote", 12);
  CHECK(munmap(m, 8192) == 0, "munmap");
  char r[16] = {0};
  CHECK(pread(fd, r, 12, 200) == 12, "pread");
  CHECK(memcmp(r, "parent-wrote", 12) == 0, "read() after munmap sees the mapping's write: %s", r);
  CHECK(pread(fd, r, 16, 100) == 16 && memcmp(r, "written-by-child", 16) == 0, "read() sees the child's write");
  /* 再映射一次，然后用 write() 改文件：映射里马上看到 */
  m = mmap(0, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  CHECK(m != MAP_FAILED, "mmap again");
  CHECK(pwrite(fd, "via-write", 9, 300) == 9, "pwrite");
  CHECK(memcmp(m + 300, "via-write", 9) == 0, "the mapping sees write(): %.9s", m + 300);
  memcpy(m + 400, "both-ways", 9);
  CHECK(pread(fd, r, 9, 400) == 9 && memcmp(r, "both-ways", 9) == 0, "read() sees the mapping without munmap");
  close(fd);
  printf("file: MAP_SHARED file mappings are shared between processes and coherent with read()/write()\n");
  return 0;
}

static volatile int go;
static void *thr(void *a) {
  while (!go) usleep(1000);
  return a;
}

static int thrfork(void) {
  pthread_t t;
  CHECK(pthread_create(&t, 0, thr, (void *)7) == 0, "pthread_create");
  pid_t p = fork();
  if (p == 0) _exit(3);
  CHECK(wait_ok(p) == 3, "child");
  go = 1;
  void *r;
  CHECK(pthread_join(t, &r) == 0 && r == (void *)7, "join after fork");
  printf("thrfork: a thread that exits after fork is joined (clear_tid on a copy-on-write page)\n");
  return 0;
}

static int forkloop(int n) {
  size_t sz = 8 << 20;
  char *b = malloc(sz);
  memset(b, 1, sz);
  long t0 = ms();
  for (int i = 0; i < n; i++) {
    pid_t p = fork();
    CHECK(p >= 0, "fork %d", i);
    if (p == 0) {
      b[i * 4096] = 2;
      _exit(0);
    }
    CHECK(wait_ok(p) == 0, "child %d", i);
  }
  printf("forkloop: %d forks of an 8 MiB process in %ld ms\n", n, ms() - t0);
  return 0;
}

struct shm {
  pthread_mutex_t mu;
  pthread_cond_t cv;
  sem_t sem;
  int turn;
  long count;
};

/* 父子各加 n 次计数，按 turn 轮流（每次都在条件变量上等对方）：叫不醒对方就卡住 */
static int pingpong(struct shm *m, const char *what, int n) {
  pthread_mutexattr_t ma;
  pthread_mutexattr_init(&ma);
  pthread_mutexattr_setpshared(&ma, PTHREAD_PROCESS_SHARED);
  CHECK(pthread_mutex_init(&m->mu, &ma) == 0, "mutex init");
  pthread_condattr_t ca;
  pthread_condattr_init(&ca);
  pthread_condattr_setpshared(&ca, PTHREAD_PROCESS_SHARED);
  CHECK(pthread_cond_init(&m->cv, &ca) == 0, "cond init");
  CHECK(sem_init(&m->sem, 1, 0) == 0, "sem init");
  m->turn = 0;
  m->count = 0;
  long t0 = ms();
  pid_t c = fork();
  CHECK(c >= 0, "fork");
  int me = c == 0 ? 1 : 0;
  for (int i = 0; i < n; i++) {
    pthread_mutex_lock(&m->mu);
    while (m->turn != me) pthread_cond_wait(&m->cv, &m->mu);
    m->count++;
    m->turn = 1 - me;
    pthread_cond_broadcast(&m->cv);
    pthread_mutex_unlock(&m->mu);
  }
  if (c == 0) {
    /* 子进程：信号量叫醒在 sem_wait 里睡着的父进程 */
    usleep(100000);
    sem_post(&m->sem);
    _exit(0);
  }
  CHECK(sem_wait(&m->sem) == 0, "sem_wait");
  CHECK(wait_ok(c) == 0, "child");
  CHECK(m->count == 2L * n, "%s: count %ld, want %d", what, m->count, 2 * n);
  printf("pshared %s: %d round trips between two processes in %ld ms\n", what, n, ms() - t0);
  return 0;
}

static int pshared(const char *path) {
  struct shm *a = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  CHECK(a != MAP_FAILED, "mmap anon");
  pingpong(a, "anonymous", 200);
  int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
  CHECK(fd >= 0 && ftruncate(fd, 4096) == 0, "open %s", path);
  struct shm *f = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  CHECK(f != MAP_FAILED, "mmap file");
  pingpong(f, "file", 200);
  printf("pshared: ok\n");
  return 0;
}

static sigjmp_buf bus_jb;
static volatile void *bus_addr;
static volatile int bus_code;
static void on_bus(int s, siginfo_t *si, void *u) {
  (void)s, (void)u;
  bus_addr = si->si_addr;
  bus_code = si->si_code;
  siglongjmp(bus_jb, 1);
}

static int sigbus(const char *path) {
  struct sigaction sa = {.sa_sigaction = on_bus, .sa_flags = SA_SIGINFO};
  sigaction(SIGBUS, &sa, 0);
  int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
  CHECK(fd >= 0 && write(fd, "abc", 3) == 3, "create %s", path);
  char *m = mmap(0, 3 * 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  CHECK(m != MAP_FAILED, "mmap");
  CHECK(m[0] == 'a' && m[3] == 0 && m[4095] == 0, "the last page past the end of the file reads zero");
  if (sigsetjmp(bus_jb, 1) == 0) {
    volatile char c = m[4096];
    (void)c;
    CHECK(0, "reading a page past the end of the file did not raise SIGBUS");
  }
  CHECK(bus_addr == m + 4096 && bus_code == 2, "SIGBUS at %p code %d (want %p, BUS_ADRERR)", bus_addr, bus_code, m + 4096);
  if (sigsetjmp(bus_jb, 1) == 0) {
    m[2 * 4096 + 5] = 1;
    CHECK(0, "writing a page past the end of the file did not raise SIGBUS");
  }
  CHECK(bus_addr == m + 2 * 4096 + 5, "SIGBUS on write at %p", bus_addr);
  int pfd[2];
  CHECK(pipe(pfd) == 0 && write(pfd[1], "xy", 2) == 2, "pipe");
  CHECK(read(pfd[0], m + 4096, 2) < 0 && errno == EFAULT, "read() into the page past the end is EFAULT");
  CHECK(ftruncate(fd, 2 * 4096) == 0, "ftruncate");
  m[4096] = 'z';
  CHECK(m[4096] == 'z', "after ftruncate the second page is accessible");
  printf("sigbus: ok\n");
  return 0;
}

int main(int argc, char **argv) {
  setvbuf(stdout, 0, _IONBF, 0);
  if (argc < 2) return 2;
  if (!strcmp(argv[1], "cow")) return cow(argc > 2 ? atoi(argv[2]) : 16);
  if (!strcmp(argv[1], "shared")) return shared();
  if (!strcmp(argv[1], "file")) return file(argc > 2 ? argv[2] : "/tmp/mapped");
  if (!strcmp(argv[1], "thrfork")) return thrfork();
  if (!strcmp(argv[1], "pshared")) return pshared(argc > 2 ? argv[2] : "/tmp/pshared");
  if (!strcmp(argv[1], "sigbus")) return sigbus(argc > 2 ? argv[2] : "/tmp/sigbus");
  if (!strcmp(argv[1], "forkloop")) return forkloop(argc > 2 ? atoi(argv[2]) : 20);
  return 2;
}
