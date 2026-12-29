/* oci-test.sh 用的 pthread 程序（glibc）：gcc -O2 -pthread [-static-pie] pthr.c
 * pthread_create / join、互斥锁、条件变量的来回传话、pthread_once、线程局部变量、gettid、
 * pthread_kill + 信号处理函数在指定线程里跑、detached 线程、sched_yield。 */
#define _GNU_SOURCE
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
static long counter, turn;
static __thread long tls = -1;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static int once_runs;
static volatile pid_t sig_tid;

static void init_once(void) { once_runs++; }

static void *work(void *arg) {
  long id = (long)arg;
  tls = id;
  pthread_once(&once, init_once);
  for (int i = 0; i < 10000; i++) {
    pthread_mutex_lock(&mu);
    counter++;
    pthread_mutex_unlock(&mu);
  }
  return (void *)(tls * 2 + (syscall(SYS_gettid) != getpid() ? 1000 : 0));
}

static void *pong(void *arg) {
  (void)arg;
  for (int k = 0; k < 100; k++) {
    pthread_mutex_lock(&mu);
    while (turn != 2 * k + 1) pthread_cond_wait(&cv, &mu);
    turn++;
    pthread_cond_broadcast(&cv);
    pthread_mutex_unlock(&mu);
  }
  return 0;
}

static void on_usr1(int s) { (void)s; sig_tid = syscall(SYS_gettid); }

static void *waiter(void *arg) {
  pid_t *me = arg;
  *me = syscall(SYS_gettid);
  for (int i = 0; i < 500 && !sig_tid; i++) usleep(2000);
  return 0;
}

static volatile int detached_ran;
static void *detached(void *arg) { (void)arg; detached_ran = 1; return 0; }

int main(void) {
  pthread_t t[4];
  for (long i = 0; i < 4; i++) pthread_create(&t[i], 0, work, (void *)i);
  long sum = 0;
  for (int i = 0; i < 4; i++) {
    void *r;
    pthread_join(t[i], &r);
    sum += (long)r;
  }
  printf("pthread: counter %ld, joined sum %ld, once %d, main tls %ld\n", counter, sum, once_runs, tls);
  pthread_t p;
  pthread_create(&p, 0, pong, 0);
  for (int k = 0; k < 100; k++) {
    pthread_mutex_lock(&mu);
    while (turn != 2 * k) pthread_cond_wait(&cv, &mu);
    turn++;
    pthread_cond_broadcast(&cv);
    pthread_mutex_unlock(&mu);
  }
  pthread_join(p, 0);
  printf("pthread: condvar ping-pong turn %ld\n", turn);
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_usr1;
  sigaction(SIGUSR1, &sa, 0);
  pid_t wtid = 0;
  pthread_t w;
  pthread_create(&w, 0, waiter, &wtid);
  while (!wtid) sched_yield();
  pthread_kill(w, SIGUSR1);
  pthread_join(w, 0);
  printf("pthread: SIGUSR1 handled in the target thread: %s\n", sig_tid == wtid ? "yes" : "no");
  pthread_attr_t at;
  pthread_attr_init(&at);
  pthread_attr_setdetachstate(&at, PTHREAD_CREATE_DETACHED);
  pthread_t d;
  pthread_create(&d, &at, detached, 0);
  for (int i = 0; i < 500 && !detached_ran; i++) usleep(1000);
  printf("pthread: detached thread ran: %d\n", detached_ran);
  puts("pthread ok");
  return 0;
}
