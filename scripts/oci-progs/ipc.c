/* oci-test.sh 用的进程间通信测试（glibc，静态）：gcc -O2 -pthread -static-pie ipc.c
 * AF_UNIX（socketpair、文件路径和抽象名字、流 / 数据报 / seqpacket、SCM_RIGHTS、SCM_CREDENTIALS、SO_PEERCRED、
 * shutdown、epoll）、eventfd、timerfd、signalfd，以及 Pod 网络命名空间里的回环（127.0.0.1、::1 和 Pod 自己的地址）。
 * 每项打一行 "ok 名字"，失败时打 "FAIL 名字: 原因" 并以 1 退出。参数：可以只跑某几项（名字的前缀）。 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/eventfd.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/timerfd.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int nok;
#define CHECK(name, cond, ...)                                                   \
  do {                                                                           \
    if (!(cond)) {                                                               \
      printf("FAIL %s: ", name);                                                 \
      printf(__VA_ARGS__);                                                       \
      printf(" (errno %s)\n", strerror(errno));                                  \
      exit(1);                                                                   \
    }                                                                            \
  } while (0)
static void ok(const char *name, const char *what) { printf("ok %s: %s\n", name, what); nok++; }

static void send_fd(int s, int fd, const char *data) {
  char ctl[CMSG_SPACE(sizeof(int))];
  memset(ctl, 0, sizeof ctl);
  struct iovec iov = {.iov_base = (void *)data, .iov_len = strlen(data)};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = ctl, .msg_controllen = sizeof ctl};
  struct cmsghdr *c = CMSG_FIRSTHDR(&m);
  c->cmsg_level = SOL_SOCKET;
  c->cmsg_type = SCM_RIGHTS;
  c->cmsg_len = CMSG_LEN(sizeof(int));
  memcpy(CMSG_DATA(c), &fd, sizeof fd);
  CHECK("scm_rights", sendmsg(s, &m, 0) == (ssize_t)strlen(data), "sendmsg");
}

static int recv_fd(int s, char *buf, size_t cap, ssize_t *got) {
  char ctl[CMSG_SPACE(sizeof(int))];
  struct iovec iov = {.iov_base = buf, .iov_len = cap};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = ctl, .msg_controllen = sizeof ctl};
  *got = recvmsg(s, &m, MSG_CMSG_CLOEXEC);
  struct cmsghdr *c = CMSG_FIRSTHDR(&m);
  if (!c || c->cmsg_type != SCM_RIGHTS) return -1;
  int fd;
  memcpy(&fd, CMSG_DATA(c), sizeof fd);
  return fd;
}

static void t_socketpair(void) {
  int sv[2];
  CHECK("socketpair", socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "socketpair");
  CHECK("socketpair", write(sv[0], "ping", 4) == 4, "write");
  char b[16] = {0};
  CHECK("socketpair", read(sv[1], b, sizeof b) == 4 && !memcmp(b, "ping", 4), "read %s", b);
  int n = -1;
  CHECK("socketpair", ioctl(sv[1], FIONREAD, &n) == 0 && n == 0, "FIONREAD %d", n);
  struct ucred uc;
  socklen_t ul = sizeof uc;
  CHECK("socketpair", getsockopt(sv[0], SOL_SOCKET, SO_PEERCRED, &uc, &ul) == 0 && uc.pid == getpid() &&
                          uc.uid == getuid(), "SO_PEERCRED pid %d uid %d", uc.pid, uc.uid);
  int ty = 0;
  socklen_t tl = sizeof ty;
  getsockopt(sv[0], SOL_SOCKET, SO_TYPE, &ty, &tl);
  CHECK("socketpair", ty == SOCK_STREAM, "SO_TYPE %d", ty);
  close(sv[0]);
  CHECK("socketpair", read(sv[1], b, sizeof b) == 0, "EOF after the peer closed");
  signal(SIGPIPE, SIG_IGN);
  CHECK("socketpair", write(sv[1], "x", 1) == -1 && errno == EPIPE, "EPIPE");
  close(sv[1]);
  ok("socketpair", "stream pair, read/write, FIONREAD, SO_PEERCRED, EOF, EPIPE");
}

static void t_rights(void) {
  /* 子进程把管道的写端经 socketpair 传给父进程，父进程往里写，子进程从读端读出来 */
  int sv[2], p[2];
  CHECK("scm_rights", socketpair(AF_UNIX, SOCK_DGRAM, 0, sv) == 0, "socketpair dgram");
  pid_t c = fork();
  if (c == 0) {
    close(sv[0]);
    CHECK("scm_rights", pipe(p) == 0, "pipe");
    send_fd(sv[1], p[1], "here is a pipe");
    close(p[1]);
    char b[64] = {0};
    ssize_t k = read(p[0], b, sizeof b - 1);
    _exit(k > 0 && strcmp(b, "through the passed fd") == 0 ? 0 : 3);
  }
  close(sv[1]);
  char b[64] = {0};
  ssize_t got;
  int fd = recv_fd(sv[0], b, sizeof b - 1, &got);
  CHECK("scm_rights", fd >= 0 && got == 14 && !strcmp(b, "here is a pipe"), "recvmsg fd %d got %zd '%s'", fd, got, b);
  CHECK("scm_rights", fcntl(fd, F_GETFD) == FD_CLOEXEC, "MSG_CMSG_CLOEXEC");
  struct stat st;
  fstat(fd, &st);
  CHECK("scm_rights", S_ISFIFO(st.st_mode), "passed fd is a pipe");
  CHECK("scm_rights", write(fd, "through the passed fd", 21) == 21, "write to passed fd");
  close(fd);
  int status = 0;
  waitpid(c, &status, 0);
  CHECK("scm_rights", WIFEXITED(status) && WEXITSTATUS(status) == 0, "child status %d", status);
  close(sv[0]);
  ok("scm_rights", "a pipe passed between processes with SCM_RIGHTS works on the other side");
}

static void t_path_stream(void) {
  const char *path = "/tmp/ipc-test.sock";
  unlink(path);
  int l = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
  struct sockaddr_un a = {.sun_family = AF_UNIX};
  strcpy(a.sun_path, path);
  CHECK("unix_path", bind(l, (void *)&a, sizeof a) == 0, "bind");
  struct stat st;
  CHECK("unix_path", stat(path, &st) == 0 && S_ISSOCK(st.st_mode), "socket file");
  CHECK("unix_path", bind(socket(AF_UNIX, SOCK_STREAM, 0), (void *)&a, sizeof a) == -1 && errno == EADDRINUSE,
        "EADDRINUSE");
  CHECK("unix_path", listen(l, 4) == 0, "listen");
  pid_t c = fork();
  if (c == 0) {
    int s = socket(AF_UNIX, SOCK_STREAM, 0);
    if (connect(s, (void *)&a, sizeof a) != 0) _exit(4);
    struct sockaddr_un pa;
    socklen_t pl = sizeof pa;
    getpeername(s, (void *)&pa, &pl);
    if (strcmp(pa.sun_path, path) != 0) _exit(5);
    const char *msg = "hello over a path socket";
    if (write(s, msg, strlen(msg)) != (ssize_t)strlen(msg)) _exit(6);
    shutdown(s, SHUT_WR);
    char b[64] = {0};
    ssize_t k = read(s, b, sizeof b - 1);
    _exit(k > 0 && strncmp(b, "echo:", 5) == 0 ? 0 : 7);
  }
  int ep = epoll_create1(0);
  struct epoll_event ev = {.events = EPOLLIN, .data.u32 = 1};
  epoll_ctl(ep, EPOLL_CTL_ADD, l, &ev);
  struct epoll_event out;
  CHECK("unix_path", epoll_wait(ep, &out, 1, 10000) == 1 && out.data.u32 == 1, "epoll on the listener");
  struct sockaddr_un ca;
  socklen_t cl = sizeof ca;
  int s = accept4(l, (void *)&ca, &cl, SOCK_CLOEXEC);
  CHECK("unix_path", s >= 0 && cl == sizeof(sa_family_t), "accept4 (unnamed client, addrlen %u)", cl);
  struct ucred uc;
  socklen_t ul = sizeof uc;
  getsockopt(s, SOL_SOCKET, SO_PEERCRED, &uc, &ul);
  CHECK("unix_path", uc.pid == c, "SO_PEERCRED pid %d, child %d", uc.pid, c);
  ev.events = EPOLLIN | EPOLLRDHUP;
  ev.data.u32 = 2;
  epoll_ctl(ep, EPOLL_CTL_ADD, s, &ev);
  char b[128] = {0};
  size_t total = 0;
  for (;;) {
    CHECK("unix_path", epoll_wait(ep, &out, 1, 10000) == 1, "epoll on the connection");
    ssize_t k = read(s, b + total, sizeof b - 1 - total);
    if (k <= 0) break;
    total += k;
  }
  CHECK("unix_path", (out.events & EPOLLRDHUP) && !strcmp(b, "hello over a path socket"), "EPOLLRDHUP and data '%s'", b);
  char reply[160];
  int n = snprintf(reply, sizeof reply, "echo:%s", b);
  CHECK("unix_path", write(s, reply, n) == n, "reply");
  int status = 0;
  waitpid(c, &status, 0);
  CHECK("unix_path", WIFEXITED(status) && WEXITSTATUS(status) == 0, "client status %d", status);
  struct sockaddr_un me;
  socklen_t ml = sizeof me;
  getsockname(l, (void *)&me, &ml);
  CHECK("unix_path", !strcmp(me.sun_path, path), "getsockname %s", me.sun_path);
  close(s);
  close(l);
  close(ep);
  unlink(path);
  struct sockaddr_un gone = a;
  int z = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK("unix_path", connect(z, (void *)&gone, sizeof gone) == -1 && errno == ENOENT, "ENOENT after unlink");
  close(z);
  ok("unix_path", "SOCK_STREAM on /tmp/ipc-test.sock between processes: bind, listen, epoll, accept4, SO_PEERCRED, shutdown, EPOLLRDHUP, getsockname/getpeername");
}

static socklen_t abs_addr(struct sockaddr_un *a, const char *name) {
  memset(a, 0, sizeof *a);
  a->sun_family = AF_UNIX;
  memcpy(a->sun_path + 1, name, strlen(name));
  return offsetof(struct sockaddr_un, sun_path) + 1 + strlen(name);
}

static void *seq_server(void *arg) {
  int l = *(int *)arg;
  int s = accept(l, 0, 0);
  char b[8];
  /* 第一条消息 16 字节，只读 8 字节：剩下的丢掉 */
  ssize_t k = recv(s, b, sizeof b, 0);
  char b2[64] = {0};
  ssize_t k2 = recv(s, b2, sizeof b2, 0);
  char rep[96];
  int n = snprintf(rep, sizeof rep, "%zd:%.8s|%zd:%s", k, b, k2, b2);
  send(s, rep, n, 0);
  close(s);
  return 0;
}

static void t_abstract_seqpacket(void) {
  struct sockaddr_un a;
  socklen_t al = abs_addr(&a, "ipc-test-seq");
  int l = socket(AF_UNIX, SOCK_SEQPACKET, 0);
  CHECK("unix_abstract", bind(l, (void *)&a, al) == 0, "bind abstract");
  CHECK("unix_abstract", listen(l, 1) == 0, "listen");
  pthread_t th;
  pthread_create(&th, 0, seq_server, &l);
  int c = socket(AF_UNIX, SOCK_SEQPACKET, 0);
  CHECK("unix_abstract", connect(c, (void *)&a, al) == 0, "connect");
  send(c, "0123456789abcdef", 16, 0);
  send(c, "second", 6, 0);
  char b[96] = {0};
  ssize_t k = recv(c, b, sizeof b - 1, 0);
  pthread_join(th, 0);
  CHECK("unix_abstract", k > 0 && !strcmp(b, "8:01234567|6:second"), "boundaries '%s'", b);
  CHECK("unix_abstract", recv(c, b, sizeof b, 0) == 0, "EOF");
  struct sockaddr_un me;
  socklen_t ml = sizeof me;
  getsockname(l, (void *)&me, &ml);
  CHECK("unix_abstract", ml == al && me.sun_path[0] == 0 && !memcmp(me.sun_path + 1, "ipc-test-seq", 12), "getsockname");
  close(c);
  close(l);
  ok("unix_abstract", "SOCK_SEQPACKET in the abstract namespace between threads keeps message boundaries");
}

static void t_dgram(void) {
  const char *pa = "/tmp/ipc-a.dg", *pb = "/tmp/ipc-b.dg";
  unlink(pa);
  unlink(pb);
  struct sockaddr_un A = {.sun_family = AF_UNIX}, B = {.sun_family = AF_UNIX};
  strcpy(A.sun_path, pa);
  strcpy(B.sun_path, pb);
  int a = socket(AF_UNIX, SOCK_DGRAM, 0), b = socket(AF_UNIX, SOCK_DGRAM | SOCK_NONBLOCK, 0);
  CHECK("unix_dgram", bind(a, (void *)&A, sizeof A) == 0 && bind(b, (void *)&B, sizeof B) == 0, "bind");
  char buf[64];
  CHECK("unix_dgram", recv(b, buf, sizeof buf, 0) == -1 && errno == EAGAIN, "EAGAIN on an empty socket");
  CHECK("unix_dgram", sendto(a, "one", 3, 0, (void *)&B, sizeof B) == 3, "sendto");
  CHECK("unix_dgram", sendto(a, "two!", 4, 0, (void *)&B, sizeof B) == 4, "sendto");
  struct sockaddr_un from;
  socklen_t fl = sizeof from;
  ssize_t k = recvfrom(b, buf, sizeof buf, 0, (void *)&from, &fl);
  CHECK("unix_dgram", k == 3 && !strcmp(from.sun_path, pa), "recvfrom %zd from %s", k, from.sun_path);
  k = recv(b, buf, 2, MSG_TRUNC);
  CHECK("unix_dgram", k == 4, "MSG_TRUNC returns the real length (%zd)", k);
  CHECK("unix_dgram", sendto(b, "reply", 5, 0, (void *)&from, fl) == 5, "reply to the sender's address");
  k = recv(a, buf, sizeof buf, 0);
  CHECK("unix_dgram", k == 5, "reply %zd", k);
  close(b);
  CHECK("unix_dgram", sendto(a, "x", 1, 0, (void *)&B, sizeof B) == -1 && errno == ECONNREFUSED, "ECONNREFUSED");
  close(a);
  unlink(pa);
  unlink(pb);
  ok("unix_dgram", "SOCK_DGRAM between two path sockets: sendto/recvfrom with the sender's address, MSG_TRUNC");
}

static void t_creds(void) {
  int sv[2];
  socketpair(AF_UNIX, SOCK_DGRAM, 0, sv);
  int on = 1;
  CHECK("scm_credentials", setsockopt(sv[1], SOL_SOCKET, SO_PASSCRED, &on, sizeof on) == 0, "SO_PASSCRED");
  /* 显式带上自己的身份 */
  struct ucred me = {.pid = getpid(), .uid = getuid(), .gid = getgid()};
  char ctl[CMSG_SPACE(sizeof me)];
  memset(ctl, 0, sizeof ctl);
  struct iovec iov = {.iov_base = "cred", .iov_len = 4};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = ctl, .msg_controllen = sizeof ctl};
  struct cmsghdr *c = CMSG_FIRSTHDR(&m);
  c->cmsg_level = SOL_SOCKET;
  c->cmsg_type = SCM_CREDENTIALS;
  c->cmsg_len = CMSG_LEN(sizeof me);
  memcpy(CMSG_DATA(c), &me, sizeof me);
  CHECK("scm_credentials", sendmsg(sv[0], &m, 0) == 4, "sendmsg");
  char rctl[CMSG_SPACE(sizeof me)], b[8];
  struct iovec riov = {.iov_base = b, .iov_len = sizeof b};
  struct msghdr r = {.msg_iov = &riov, .msg_iovlen = 1, .msg_control = rctl, .msg_controllen = sizeof rctl};
  CHECK("scm_credentials", recvmsg(sv[1], &r, 0) == 4, "recvmsg");
  struct cmsghdr *rc = CMSG_FIRSTHDR(&r);
  CHECK("scm_credentials", rc && rc->cmsg_type == SCM_CREDENTIALS, "a SCM_CREDENTIALS message");
  struct ucred got;
  memcpy(&got, CMSG_DATA(rc), sizeof got);
  CHECK("scm_credentials", got.pid == me.pid && got.uid == me.uid && got.gid == me.gid, "pid %d uid %d", got.pid, got.uid);
  /* 没带的时候也给（内核填发送方的身份） */
  send(sv[0], "auto", 4, 0);
  r.msg_controllen = sizeof rctl;
  CHECK("scm_credentials", recvmsg(sv[1], &r, 0) == 4 && CMSG_FIRSTHDR(&r), "implicit credentials");
  close(sv[0]);
  close(sv[1]);
  ok("scm_credentials", "SO_PASSCRED + SCM_CREDENTIALS (explicit and implicit)");
}

static void *ev_writer(void *arg) {
  usleep(50000);
  uint64_t v = 5;
  write(*(int *)arg, &v, 8);
  return 0;
}

static void t_eventfd(void) {
  int e = eventfd(2, EFD_CLOEXEC);
  uint64_t v = 0;
  CHECK("eventfd", read(e, &v, 8) == 8 && v == 2, "initial value %lu", (unsigned long)v);
  pthread_t th;
  pthread_create(&th, 0, ev_writer, &e);
  struct pollfd p = {.fd = e, .events = POLLIN};
  CHECK("eventfd", poll(&p, 1, 5000) == 1 && (p.revents & POLLIN), "poll wakes when another thread writes");
  CHECK("eventfd", read(e, &v, 8) == 8 && v == 5, "value %lu", (unsigned long)v);
  pthread_join(th, 0);
  close(e);
  int s = eventfd(3, EFD_SEMAPHORE | EFD_NONBLOCK);
  int n = 0;
  while (read(s, &v, 8) == 8 && v == 1) n++;
  CHECK("eventfd", n == 3 && errno == EAGAIN, "semaphore reads %d", n);
  close(s);
  ok("eventfd", "counter, blocking poll woken by a thread, EFD_SEMAPHORE, EFD_NONBLOCK");
}

static void t_timerfd(void) {
  int t = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC);
  struct itimerspec its = {.it_value = {0, 30 * 1000000}, .it_interval = {0, 30 * 1000000}};
  struct timespec t0, t1;
  clock_gettime(CLOCK_MONOTONIC, &t0);
  CHECK("timerfd", timerfd_settime(t, 0, &its, 0) == 0, "settime");
  int ep = epoll_create1(0);
  struct epoll_event ev = {.events = EPOLLIN, .data.fd = t};
  epoll_ctl(ep, EPOLL_CTL_ADD, t, &ev);
  uint64_t total = 0;
  while (total < 4) {
    struct epoll_event out;
    CHECK("timerfd", epoll_wait(ep, &out, 1, 5000) == 1, "epoll_wait");
    uint64_t k = 0;
    CHECK("timerfd", read(t, &k, 8) == 8 && k >= 1, "expirations %lu", (unsigned long)k);
    total += k;
  }
  clock_gettime(CLOCK_MONOTONIC, &t1);
  long ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;
  CHECK("timerfd", ms >= 110, "4 expirations of 30 ms took %ld ms", ms);
  struct itimerspec cur;
  timerfd_gettime(t, &cur);
  CHECK("timerfd", cur.it_interval.tv_nsec == 30 * 1000000, "gettime interval");
  struct itimerspec off = {0};
  timerfd_settime(t, 0, &off, 0);
  fcntl(t, F_SETFL, O_NONBLOCK);
  uint64_t k;
  CHECK("timerfd", read(t, &k, 8) == -1 && errno == EAGAIN, "disarmed");
  /* 绝对时刻：已经过去的时刻马上到期 */
  struct itimerspec abs = {.it_value = t0};
  timerfd_settime(t, TFD_TIMER_ABSTIME, &abs, 0);
  CHECK("timerfd", read(t, &k, 8) == 8 && k == 1, "TFD_TIMER_ABSTIME in the past");
  close(t);
  close(ep);
  ok("timerfd", "a 30 ms periodic CLOCK_MONOTONIC timer through epoll, gettime, disarm, TFD_TIMER_ABSTIME");
}

static void t_signalfd(void) {
  sigset_t m;
  sigemptyset(&m);
  sigaddset(&m, SIGUSR1);
  sigaddset(&m, SIGUSR2);
  sigprocmask(SIG_BLOCK, &m, 0);
  int s = signalfd(-1, &m, SFD_CLOEXEC);
  CHECK("signalfd", s >= 0, "signalfd");
  struct pollfd p = {.fd = s, .events = POLLIN};
  CHECK("signalfd", poll(&p, 1, 0) == 0, "nothing pending");
  kill(getpid(), SIGUSR1);
  CHECK("signalfd", poll(&p, 1, 2000) == 1, "poll sees the signal");
  struct signalfd_siginfo si;
  CHECK("signalfd", read(s, &si, sizeof si) == sizeof si && si.ssi_signo == SIGUSR1 && si.ssi_pid == (uint32_t)getpid(),
        "signo %u pid %u", si.ssi_signo, si.ssi_pid);
  /* 子进程给父进程发 SIGUSR2 */
  pid_t c = fork();
  if (c == 0) {
    kill(getppid(), SIGUSR2);
    _exit(0);
  }
  CHECK("signalfd", read(s, &si, sizeof si) == sizeof si && si.ssi_signo == SIGUSR2 && si.ssi_pid == (uint32_t)c,
        "signo %u from pid %u (child %d)", si.ssi_signo, si.ssi_pid, c);
  waitpid(c, 0, 0);
  close(s);
  ok("signalfd", "blocked SIGUSR1 / SIGUSR2 read from a signalfd with the sender's pid");
}

struct lo { int fam; int port; const char *ip; char seen[64]; };

static void *lo_server(void *arg) {
  struct lo *x = arg;
  int l = socket(x->fam, SOCK_STREAM, 0);
  int on = 1;
  setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &on, sizeof on);
  struct sockaddr_storage ss = {0};
  socklen_t sl;
  if (x->fam == AF_INET) {
    struct sockaddr_in *a = (void *)&ss;
    a->sin_family = AF_INET;
    a->sin_port = htons(x->port);
    inet_pton(AF_INET, x->ip, &a->sin_addr);
    sl = sizeof *a;
  } else {
    struct sockaddr_in6 *a = (void *)&ss;
    a->sin6_family = AF_INET6;
    a->sin6_port = htons(x->port);
    inet_pton(AF_INET6, x->ip, &a->sin6_addr);
    sl = sizeof *a;
  }
  if (bind(l, (void *)&ss, sl) != 0 || listen(l, 2) != 0) { snprintf(x->seen, 64, "bind/listen: %s", strerror(errno)); return 0; }
  struct sockaddr_storage peer;
  socklen_t pl = sizeof peer;
  int s = accept(l, (void *)&peer, &pl);
  char ip[64] = "?";
  if (peer.ss_family == AF_INET) inet_ntop(AF_INET, &((struct sockaddr_in *)&peer)->sin_addr, ip, sizeof ip);
  else inet_ntop(AF_INET6, &((struct sockaddr_in6 *)&peer)->sin6_addr, ip, sizeof ip);
  char b[32] = {0};
  ssize_t k = read(s, b, sizeof b - 1);
  snprintf(x->seen, 64, "%s from %s", k > 0 ? b : "(nothing)", ip);
  write(s, "pong", 4);
  close(s);
  close(l);
  return 0;
}

static void lo_tcp(int fam, int port, const char *ip, const char *want_peer) {
  struct lo x = {.fam = fam, .port = port, .ip = ip};
  pthread_t th;
  pthread_create(&th, 0, lo_server, &x);
  int c = socket(fam, SOCK_STREAM, 0);
  struct sockaddr_storage ss = {0};
  socklen_t sl;
  if (fam == AF_INET) {
    struct sockaddr_in *a = (void *)&ss;
    a->sin_family = AF_INET; a->sin_port = htons(port); inet_pton(AF_INET, ip, &a->sin_addr); sl = sizeof *a;
  } else {
    struct sockaddr_in6 *a = (void *)&ss;
    a->sin6_family = AF_INET6; a->sin6_port = htons(port); inet_pton(AF_INET6, ip, &a->sin6_addr); sl = sizeof *a;
  }
  int r = -1;
  for (int i = 0; i < 100 && r != 0; i++) {
    r = connect(c, (void *)&ss, sl);
    if (r != 0) { close(c); c = socket(fam, SOCK_STREAM, 0); usleep(20000); }
  }
  CHECK("loopback", r == 0, "connect to %s:%d", ip, port);
  write(c, "ping", 4);
  char b[8] = {0};
  CHECK("loopback", read(c, b, sizeof b) == 4 && !strcmp(b, "pong"), "reply from %s", ip);
  pthread_join(th, 0);
  char want[80];
  snprintf(want, sizeof want, "ping from %s", want_peer);
  CHECK("loopback", !strcmp(x.seen, want), "server saw '%s', wanted '%s'", x.seen, want);
  close(c);
}

static void t_loopback(void) {
  lo_tcp(AF_INET, 13190, "127.0.0.1", "127.0.0.1");
  lo_tcp(AF_INET6, 13191, "::1", "::1");
  /* UDP 回环：同一个 socket 发给自己 */
  int u = socket(AF_INET, SOCK_DGRAM, 0);
  struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(13192), .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
  CHECK("loopback", bind(u, (void *)&a, sizeof a) == 0, "udp bind 127.0.0.1");
  CHECK("loopback", sendto(u, "self", 4, 0, (void *)&a, sizeof a) == 4, "udp sendto");
  struct pollfd p = {.fd = u, .events = POLLIN};
  CHECK("loopback", poll(&p, 1, 5000) == 1, "udp poll");
  char b[8] = {0};
  struct sockaddr_in from;
  socklen_t fl = sizeof from;
  CHECK("loopback", recvfrom(u, b, sizeof b, 0, (void *)&from, &fl) == 4 && !strcmp(b, "self") &&
                        from.sin_addr.s_addr == htonl(INADDR_LOOPBACK), "udp datagram to itself");
  close(u);
  /* 没人听的端口：马上 connection refused */
  int c = socket(AF_INET, SOCK_STREAM, 0);
  a.sin_port = htons(13193);
  CHECK("loopback", connect(c, (void *)&a, sizeof a) == -1 && errno == ECONNREFUSED, "refused on a closed port");
  close(c);
  /* Pod 自己的地址：环境变量 POD_IP，没有时从 /etc/hosts 里找主机名那一行（运行时写的） */
  const char *pip = getenv("POD_IP");
  static char hip[64];
  if (!pip || !*pip) {
    char host[128] = {0}, line[256];
    gethostname(host, sizeof host - 1);
    FILE *f = fopen("/etc/hosts", "r");
    while (f && fgets(line, sizeof line, f)) {
      char ip[64], name[128];
      if (sscanf(line, "%63s %127s", ip, name) == 2 && !strcmp(name, host) && strchr(ip, '.')) {
        strcpy(hip, ip);
        pip = hip;
      }
    }
    if (f) fclose(f);
  }
  if (pip && *pip) {
    lo_tcp(AF_INET, 13194, pip, pip);
    /* 绑在 127.0.0.1 上的监听：经 Pod IP 连不上（只收发往回环的连接） */
    int l = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in la = {.sin_family = AF_INET, .sin_port = htons(13195), .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    CHECK("loopback", bind(l, (void *)&la, sizeof la) == 0 && listen(l, 1) == 0, "listen on 127.0.0.1:13195");
    struct sockaddr_in pa = {.sin_family = AF_INET, .sin_port = htons(13195)};
    inet_pton(AF_INET, pip, &pa.sin_addr);
    int c1 = socket(AF_INET, SOCK_STREAM, 0);
    CHECK("loopback", connect(c1, (void *)&pa, sizeof pa) == -1 && errno == ECONNREFUSED,
          "a listener bound to 127.0.0.1 is not reachable at the Pod IP");
    int c2 = socket(AF_INET, SOCK_STREAM, 0);
    CHECK("loopback", connect(c2, (void *)&la, sizeof la) == 0, "but it is at 127.0.0.1");
    close(c1);
    close(c2);
    close(l);
  }
  ok("loopback", pip && *pip ? "TCP over 127.0.0.1 and ::1 between threads, UDP to itself, refused port, own Pod IP, a 127.0.0.1 listener stays local"
                              : "TCP over 127.0.0.1 and ::1 between threads, UDP to itself, refused port");
}

int main(int argc, char **argv) {
  setvbuf(stdout, 0, _IONBF, 0);
  struct { const char *name; void (*f)(void); } tests[] = {
      {"socketpair", t_socketpair}, {"scm_rights", t_rights},     {"unix_path", t_path_stream},
      {"unix_abstract", t_abstract_seqpacket}, {"unix_dgram", t_dgram}, {"scm_credentials", t_creds},
      {"eventfd", t_eventfd},       {"timerfd", t_timerfd},       {"signalfd", t_signalfd},
      {"loopback", t_loopback},
  };
  for (size_t i = 0; i < sizeof tests / sizeof tests[0]; i++) {
    int want = argc < 2;
    for (int j = 1; j < argc; j++)
      if (!strncmp(tests[i].name, argv[j], strlen(argv[j]))) want = 1;
    if (want) tests[i].f();
  }
  printf("ipc: all %d checks passed\n", nok);
  return 0;
}
