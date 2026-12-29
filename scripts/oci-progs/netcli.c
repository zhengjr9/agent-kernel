/* oci-test.sh 用的网络客户端（glibc，静态）：gcc -O2 -static-pie netcli.c
 *   netcli tcp 地址 端口 路径：connect（非阻塞 + poll 等连上，再改回阻塞）、发 HTTP/1.0 请求、读到对方关闭；
 *   netcli udp 地址 端口 内容：sendto、poll 等 3 秒、recvfrom，打印回答和对方地址。地址可以是 IPv4 或 IPv6。 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static int mkaddr(const char *ip, int port, struct sockaddr_storage *ss, socklen_t *len) {
  memset(ss, 0, sizeof *ss);
  struct sockaddr_in *a = (void *)ss;
  struct sockaddr_in6 *b = (void *)ss;
  if (inet_pton(AF_INET, ip, &a->sin_addr) == 1) {
    a->sin_family = AF_INET; a->sin_port = htons(port); *len = sizeof *a; return AF_INET;
  }
  if (inet_pton(AF_INET6, ip, &b->sin6_addr) == 1) {
    b->sin6_family = AF_INET6; b->sin6_port = htons(port); *len = sizeof *b; return AF_INET6;
  }
  return -1;
}

int main(int argc, char **argv) {
  setvbuf(stdout, 0, _IONBF, 0);
  if (argc < 5) { fprintf(stderr, "usage: netcli tcp|udp addr port arg\n"); return 2; }
  struct sockaddr_storage ss;
  socklen_t sl;
  int fam = mkaddr(argv[2], atoi(argv[3]), &ss, &sl);
  if (fam < 0) { fprintf(stderr, "bad address %s\n", argv[2]); return 2; }
  if (strcmp(argv[1], "tcp") == 0) {
    int s = socket(fam, SOCK_STREAM | SOCK_NONBLOCK, 0);
    int r = connect(s, (void *)&ss, sl);
    if (r < 0 && errno != EINPROGRESS) { printf("connect: %s\n", strerror(errno)); return 1; }
    struct pollfd p = {.fd = s, .events = POLLOUT};
    if (poll(&p, 1, 20000) != 1) { printf("connect: timed out\n"); return 1; }
    int err = 0;
    socklen_t el = sizeof err;
    getsockopt(s, SOL_SOCKET, SO_ERROR, &err, &el);
    if (err) { printf("connect: %s\n", strerror(err)); return 1; }
    fcntl(s, F_SETFL, fcntl(s, F_GETFL) & ~O_NONBLOCK);
    struct sockaddr_storage me;
    socklen_t ml = sizeof me;
    getsockname(s, (void *)&me, &ml);
    char req[512];
    int n = snprintf(req, sizeof req, "GET %s HTTP/1.0\r\nHost: %s\r\n\r\n", argv[4], argv[2]);
    send(s, req, n, MSG_NOSIGNAL);
    char buf[4096];
    int total = 0;
    ssize_t k;
    while ((k = recv(s, buf + total, sizeof buf - 1 - total, 0)) > 0) total += k;
    buf[total] = 0;
    char *body = strstr(buf, "\r\n\r\n");
    printf("tcp: %d bytes, status line '%.15s', body: %s", total, buf, body ? body + 4 : "(none)\n");
    close(s);
    return total > 0 ? 0 : 1;
  }
  int s = socket(fam, SOCK_DGRAM, 0);
  if (sendto(s, argv[4], strlen(argv[4]), 0, (void *)&ss, sl) < 0) { printf("sendto: %s\n", strerror(errno)); return 1; }
  struct pollfd p = {.fd = s, .events = POLLIN};
  if (poll(&p, 1, 3000) != 1) { printf("udp: no answer\n"); return 1; }
  char buf[1024];
  struct sockaddr_storage from;
  socklen_t fl = sizeof from;
  ssize_t k = recvfrom(s, buf, sizeof buf - 1, 0, (void *)&from, &fl);
  buf[k < 0 ? 0 : k] = 0;
  printf("udp: %s\n", buf);
  return 0;
}
