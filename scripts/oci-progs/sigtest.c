/* oci-test.sh 用的信号测试（glibc）：gcc -O2 [-static-pie] sigtest.c
 *   sigtest          处理函数（SA_SIGINFO：si_pid、si_code）、屏蔽 / 挂起 / 解除屏蔽、alarm + pause、
 *                    SIGCHLD、SIGPIPE（忽略后 write 得到 EPIPE；默认动作结束子进程）、kill 子进程（WTERMSIG）、
 *                    SA_RESTART 的 read、备用信号栈上的 SIGSEGV 处理函数、raise 的默认动作；
 *   sigtest term F   装 SIGTERM 处理函数，一直等；收到后把 "graceful" 写进文件 F、以 0 退出（Pod 删除时的优雅退出）。 */
#include <errno.h>
#include <fcntl.h>
#include <setjmp.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile int got_usr1, got_alrm, got_chld, usr1_code, usr1_pid, got_term;
static sigjmp_buf jb;
static volatile void *segv_addr;
static volatile int on_alt;
static char altstack[64 * 1024];

static void h_usr1(int s, siginfo_t *si, void *uc) {
  (void)s; (void)uc;
  got_usr1++;
  usr1_code = si->si_code;
  usr1_pid = si->si_pid;
}
static void h_alrm(int s) { (void)s; got_alrm++; }
static void h_chld(int s) { (void)s; got_chld++; }
static void h_term(int s) { (void)s; got_term = 1; }
static void h_segv(int s, siginfo_t *si, void *uc) {
  (void)s; (void)uc;
  segv_addr = si->si_addr;
  char here;
  on_alt = (&here >= altstack && &here < altstack + sizeof altstack);
  siglongjmp(jb, 1);
}

int main(int argc, char **argv) {
  setvbuf(stdout, 0, _IONBF, 0);
  if (argc > 2 && strcmp(argv[1], "term") == 0) {
    signal(SIGTERM, h_term);
    printf("sigtest: pid %d waiting for SIGTERM\n", getpid());
    while (!got_term) pause();
    int fd = open(argv[2], O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) { write(fd, "graceful\n", 9); close(fd); }
    printf("sigtest: got SIGTERM, wrote %s, exiting 0\n", argv[2]);
    return 0;
  }
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_sigaction = h_usr1;
  sa.sa_flags = SA_SIGINFO;
  sigaction(SIGUSR1, &sa, 0);
  kill(getpid(), SIGUSR1);
  printf("handler: got_usr1=%d si_code=%d si_pid_is_self=%d\n", got_usr1, usr1_code, usr1_pid == getpid());
  sigset_t set, old;
  sigemptyset(&set);
  sigaddset(&set, SIGUSR1);
  sigprocmask(SIG_BLOCK, &set, &old);
  raise(SIGUSR1);
  sigset_t pend;
  sigpending(&pend);
  int was_pending = sigismember(&pend, SIGUSR1), before = got_usr1;
  sigprocmask(SIG_SETMASK, &old, 0);
  printf("mask: pending while blocked=%d, delivered on unblock=%d\n", was_pending, got_usr1 == before + 1);
  signal(SIGALRM, h_alrm);
  alarm(1);
  pause();
  printf("alarm+pause: got_alrm=%d\n", got_alrm);
  signal(SIGCHLD, h_chld);
  pid_t c = fork();
  if (c == 0) _exit(5);
  int st;
  waitpid(c, &st, 0);
  printf("child: exit %d, SIGCHLD handled=%d\n", WEXITSTATUS(st), got_chld > 0);
  int pf[2];
  pipe(pf);
  close(pf[0]);
  signal(SIGPIPE, SIG_IGN);
  int w = write(pf[1], "x", 1);
  printf("SIGPIPE ignored: write=%d errno=EPIPE:%d\n", w, errno == EPIPE);
  signal(SIGPIPE, SIG_DFL);
  c = fork();
  if (c == 0) { write(pf[1], "x", 1); _exit(0); }
  waitpid(c, &st, 0);
  printf("SIGPIPE default: child killed by signal %d\n", WIFSIGNALED(st) ? WTERMSIG(st) : 0);
  c = fork();
  if (c == 0) { for (;;) pause(); }
  usleep(50000);
  kill(c, SIGTERM);
  waitpid(c, &st, 0);
  printf("kill: child killed by signal %d\n", WIFSIGNALED(st) ? WTERMSIG(st) : 0);
  /* SA_RESTART：子进程 200 ms 后才写管道，中途的 SIGALRM 不打断父进程的 read */
  int p2[2];
  pipe(p2);
  sa.sa_handler = h_alrm;
  sa.sa_flags = SA_RESTART;
  sigaction(SIGALRM, &sa, 0);
  c = fork();
  if (c == 0) { usleep(300000); write(p2[1], "ok", 2); _exit(0); }
  close(p2[1]);
  ualarm(100000, 0);
  char b[8] = {0};
  int r = read(p2[0], b, sizeof b - 1);
  waitpid(c, 0, 0);
  printf("SA_RESTART read: %d bytes '%s', alarms %d\n", r, b, got_alrm);
  stack_t ss = {.ss_sp = altstack, .ss_size = sizeof altstack, .ss_flags = 0};
  sigaltstack(&ss, 0);
  sa.sa_sigaction = h_segv;
  sa.sa_flags = SA_SIGINFO | SA_ONSTACK;
  sigaction(SIGSEGV, &sa, 0);
  if (sigsetjmp(jb, 1) == 0) *(volatile int *)0x1234 = 1;
  printf("SIGSEGV handler: si_addr=%p on the alternate stack=%d\n", (void *)segv_addr, on_alt);
  c = fork();
  if (c == 0) { signal(SIGSEGV, SIG_DFL); abort(); }
  waitpid(c, &st, 0);
  printf("abort: child killed by signal %d\n", WIFSIGNALED(st) ? WTERMSIG(st) : 0);
  puts("signals ok");
  return 0;
}
