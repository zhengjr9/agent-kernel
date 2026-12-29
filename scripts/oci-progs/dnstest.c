/* oci-test.sh 用的名字解析测试（glibc；静态和动态链接各编一份）：
 *   dnstest addr 名字...          getaddrinfo（AF_UNSPEC）：每个名字打一行 "名字 -> 地址 地址…"，查不到打 "名字 -> error: 原因"
 *   dnstest srv 名字...            res_query 查 SRV：打 "srv 优先级 权重 端口 目标"
 *   dnstest ptr 名字...            res_query 查 PTR（名字是 d.c.b.a.in-addr.arpa 这样的）：打 "ptr 目标"
 *   dnstest tcp 名字               和 addr 一样，但 resolv.conf 加 use-vc（解析器只用 TCP 问）
 *   dnstest get 名字 端口 路径     getaddrinfo + connect + HTTP/1.0 GET，打出响应体 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <arpa/nameser.h>
#include <netdb.h>
#include <netinet/in.h>
#include <resolv.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static int addr(const char *name) {
  struct addrinfo hints = {.ai_family = AF_UNSPEC, .ai_socktype = SOCK_STREAM}, *res;
  int r = getaddrinfo(name, "80", &hints, &res);
  if (r != 0) {
    printf("%s -> error: %s\n", name, gai_strerror(r));
    return 1;
  }
  printf("%s ->", name);
  for (struct addrinfo *a = res; a; a = a->ai_next) {
    char ip[64];
    void *p = a->ai_family == AF_INET ? (void *)&((struct sockaddr_in *)a->ai_addr)->sin_addr
                                      : (void *)&((struct sockaddr_in6 *)a->ai_addr)->sin6_addr;
    inet_ntop(a->ai_family, p, ip, sizeof ip);
    printf(" %s", ip);
  }
  printf("\n");
  freeaddrinfo(res);
  return 0;
}

/* 跳过报文里的一个名字（可能是压缩指针），返回名字后面的位置 */
static const unsigned char *skip_name(const unsigned char *p, const unsigned char *end) {
  while (p < end) {
    if (*p == 0) return p + 1;
    if ((*p & 0xc0) == 0xc0) return p + 2;
    p += *p + 1;
  }
  return end;
}

static int query(const char *name, int type) {
  unsigned char buf[4096];
  int n = res_query(name, C_IN, type, buf, sizeof buf);
  if (n < 0) {
    printf("%s -> error: %s\n", name, hstrerror(h_errno));
    return 1;
  }
  const unsigned char *end = buf + n, *p = buf + 12;
  int qd = buf[4] << 8 | buf[5], an = buf[6] << 8 | buf[7];
  for (int i = 0; i < qd; i++) p = skip_name(p, end) + 4;
  int found = 0;
  for (int i = 0; i < an && p < end; i++) {
    p = skip_name(p, end);
    if (p + 10 > end) break;
    int ty = p[0] << 8 | p[1], len = p[8] << 8 | p[9];
    const unsigned char *rd = p + 10;
    char target[256];
    if (ty == T_SRV && type == T_SRV) {
      dn_expand(buf, end, rd + 6, target, sizeof target);
      printf("srv %d %d %d %s\n", rd[0] << 8 | rd[1], rd[2] << 8 | rd[3], rd[4] << 8 | rd[5], target);
      found++;
    } else if (ty == T_PTR && type == T_PTR) {
      dn_expand(buf, end, rd, target, sizeof target);
      printf("ptr %s\n", target);
      found++;
    }
    p = rd + len;
  }
  if (!found) printf("%s -> no records\n", name);
  return found ? 0 : 1;
}

static int get(const char *name, const char *port, const char *path) {
  struct addrinfo hints = {.ai_family = AF_UNSPEC, .ai_socktype = SOCK_STREAM}, *res;
  int r = getaddrinfo(name, port, &hints, &res);
  if (r != 0) {
    printf("get %s: %s\n", name, gai_strerror(r));
    return 1;
  }
  int s = -1;
  for (struct addrinfo *a = res; a; a = a->ai_next) {
    s = socket(a->ai_family, SOCK_STREAM, 0);
    if (connect(s, a->ai_addr, a->ai_addrlen) == 0) break;
    close(s);
    s = -1;
  }
  freeaddrinfo(res);
  if (s < 0) {
    printf("get %s: cannot connect\n", name);
    return 1;
  }
  char req[512];
  int k = snprintf(req, sizeof req, "GET %s HTTP/1.0\r\nHost: %s\r\n\r\n", path, name);
  write(s, req, k);
  char b[8192];
  int total = 0;
  ssize_t got;
  while ((got = read(s, b + total, sizeof b - 1 - total)) > 0) total += got;
  b[total] = 0;
  char *body = strstr(b, "\r\n\r\n");
  printf("get %s: %s", name, body ? body + 4 : b);
  close(s);
  return 0;
}

int main(int argc, char **argv) {
  setvbuf(stdout, 0, _IONBF, 0);
  if (argc < 3) {
    fprintf(stderr, "usage: dnstest addr|srv|ptr|tcp|get ...\n");
    return 2;
  }
  int bad = 0;
  if (!strcmp(argv[1], "addr") || !strcmp(argv[1], "tcp")) {
    if (!strcmp(argv[1], "tcp")) {
      res_init();
      _res.options |= RES_USEVC;
    }
    for (int i = 2; i < argc; i++) bad |= addr(argv[i]);
  } else if (!strcmp(argv[1], "srv")) {
    for (int i = 2; i < argc; i++) bad |= query(argv[i], T_SRV);
  } else if (!strcmp(argv[1], "ptr")) {
    for (int i = 2; i < argc; i++) bad |= query(argv[i], T_PTR);
  } else if (!strcmp(argv[1], "get") && argc >= 5) {
    bad = get(argv[2], argv[3], argv[4]);
  } else {
    return 2;
  }
  return bad;
}
