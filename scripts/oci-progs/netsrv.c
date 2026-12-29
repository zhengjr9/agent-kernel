/* oci-test.sh 用的网络服务（glibc，静态）：gcc -O2 -static-pie netsrv.c
 *   netsrv TCP端口 UDP端口：在 Pod 自己的地址上监听（IPv6 的 [::]，IPv4 也收），用 epoll 同时等 TCP 的
 *   新连接、连接上的请求和 UDP 数据报；TCP 回一个 HTTP/1.0 响应（带请求的路径和对方地址），UDP 回 "pong:内容"。
 *   收到 SIGTERM 时打印一行、以 0 退出。 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <unistd.h>

static volatile int stop;
static void on_term(int s) { (void)s; stop = 1; }

int main(int argc, char **argv) {
  int tport = argc > 1 ? atoi(argv[1]) : 8080, uport = argc > 2 ? atoi(argv[2]) : 9090;
  char host[64] = "?";
  gethostname(host, sizeof host);
  setvbuf(stdout, 0, _IONBF, 0);
  signal(SIGTERM, on_term);
  signal(SIGPIPE, SIG_IGN);
  int one = 1, v6 = 1;
  int ls = socket(AF_INET6, SOCK_STREAM | SOCK_CLOEXEC, 0);
  struct sockaddr_in6 a6 = {.sin6_family = AF_INET6, .sin6_port = htons(tport), .sin6_addr = in6addr_any};
  struct sockaddr_in t4 = {.sin_family = AF_INET, .sin_port = htons(tport), .sin_addr.s_addr = INADDR_ANY};
  if (ls < 0) { v6 = 0; ls = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0); }
  setsockopt(ls, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
  if (ls < 0 || (v6 ? bind(ls, (void *)&a6, sizeof a6) : bind(ls, (void *)&t4, sizeof t4)) || listen(ls, 8)) { perror("tcp listen"); return 1; }
  int us = socket(AF_INET, SOCK_DGRAM, 0);
  struct sockaddr_in a4 = {.sin_family = AF_INET, .sin_port = htons(uport), .sin_addr.s_addr = INADDR_ANY};
  if (us < 0 || bind(us, (void *)&a4, sizeof a4)) { perror("udp bind"); return 1; }
  struct sockaddr_in6 me;
  socklen_t ml = sizeof me;
  getsockname(ls, (void *)&me, &ml);
  /* sin_port 和 sin6_port 在同一个偏移上 */
  int ep = epoll_create1(EPOLL_CLOEXEC);
  struct epoll_event ev = {.events = EPOLLIN, .data.fd = ls};
  epoll_ctl(ep, EPOLL_CTL_ADD, ls, &ev);
  ev.data.fd = us;
  epoll_ctl(ep, EPOLL_CTL_ADD, us, &ev);
  printf("netsrv %s: listening on tcp %s:%d (getsockname port %d) and udp 0.0.0.0:%d\n", host, v6 ? "[::]" : "0.0.0.0", tport, ntohs(me.sin6_port), uport);
  int served = 0;
  while (!stop) {
    struct epoll_event got[8];
    int n = epoll_wait(ep, got, 8, 1000);
    if (n < 0 && errno == EINTR) continue;
    for (int i = 0; i < n; i++) {
      int fd = got[i].data.fd;
      if (fd == ls) {
        struct sockaddr_storage peer;
        socklen_t pl = sizeof peer;
        int c = accept4(ls, (void *)&peer, &pl, SOCK_CLOEXEC);
        if (c < 0) continue;
        setsockopt(c, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
        char who[64] = "?";
        if (peer.ss_family == AF_INET6) inet_ntop(AF_INET6, &((struct sockaddr_in6 *)&peer)->sin6_addr, who, sizeof who);
        else inet_ntop(AF_INET, &((struct sockaddr_in *)&peer)->sin_addr, who, sizeof who);
        ev.events = EPOLLIN;
        ev.data.fd = c;
        epoll_ctl(ep, EPOLL_CTL_ADD, c, &ev);
        printf("netsrv: connection from %s\n", who);
      } else if (fd == us) {
        char b[512];
        struct sockaddr_in from;
        socklen_t fl = sizeof from;
        ssize_t k = recvfrom(us, b, sizeof b - 1, 0, (void *)&from, &fl);
        if (k < 0) continue;
        b[k] = 0;
        char r[600];
        int rl = snprintf(r, sizeof r, "pong:%s from %s", b, host);
        sendto(us, r, rl, 0, (void *)&from, fl);
        printf("netsrv: udp from %s: %s\n", inet_ntoa(from.sin_addr), b);
      } else {
        char b[2048];
        ssize_t k = read(fd, b, sizeof b - 1);
        if (k <= 0) { epoll_ctl(ep, EPOLL_CTL_DEL, fd, 0); close(fd); continue; }
        b[k] = 0;
        char path[256] = "/";
        sscanf(b, "%*s %255s", path);
        char body[512];
        int bl = snprintf(body, sizeof body, "hello from %s, path %s, request %d\n", host, path, ++served);
        char resp[1024];
        int rl = snprintf(resp, sizeof resp, "HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\nContent-Length: %d\r\n\r\n%s", bl, body);
        write(fd, resp, rl);
        epoll_ctl(ep, EPOLL_CTL_DEL, fd, 0);
        shutdown(fd, SHUT_WR);
        close(fd);
      }
    }
  }
  printf("netsrv: SIGTERM after %d requests, exiting\n", served);
  return 0;
}
