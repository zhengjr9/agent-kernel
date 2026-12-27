/* oci-test.sh 用的多合一小工具（按 argv[0] 的文件名或者第一个参数选命令），静态 PIE 编译：
 *   gcc -static-pie -O2 -o ocibox ocibox.c
 * 只用 glibc 的普通接口（stdio、open/read/write、opendir、fork/execvp/waitpid、pipe/dup2），
 * 测试的是内核的 Linux 系统调用 ABI：文件、目录、管道、fork + execve + wait4、环境变量、退出码。
 *
 * 命令：echo、cat、ls [-l]、pwd、env、id、exit N、true、false、sleep 秒、mkdir、rm、write 文件 内容、
 *       append 文件 内容、stat 文件、uname、sh -c "命令行"（; && || | > >> < 'x' "x" $VAR $?）。
 * 不认识的命令名按 hello 处理：打印参数和 GREETING，以第二个参数（数字）作为退出码。 */
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int cmd_main(int argc, char **argv);

static int cat_fd(int fd) {
  char buf[4096];
  ssize_t n;
  while ((n = read(fd, buf, sizeof buf)) > 0)
    if (write(1, buf, n) != n) return 1;
  return n < 0;
}

static int do_ls(int argc, char **argv) {
  int lng = 0, rc = 0, i = 1;
  if (i < argc && strcmp(argv[i], "-l") == 0) lng = 1, i++;
  const char *dirs[64];
  int nd = 0;
  for (; i < argc && nd < 64; i++) dirs[nd++] = argv[i];
  if (nd == 0) dirs[nd++] = ".";
  for (int d = 0; d < nd; d++) {
    DIR *dp = opendir(dirs[d]);
    if (!dp) {
      fprintf(stderr, "ls: %s: %s\n", dirs[d], strerror(errno));
      rc = 1;
      continue;
    }
    char *names[512];
    int n = 0;
    struct dirent *e;
    while ((e = readdir(dp)) && n < 512)
      if (e->d_name[0] != '.') names[n++] = strdup(e->d_name);
    closedir(dp);
    for (int a = 0; a < n; a++)
      for (int b = a + 1; b < n; b++)
        if (strcmp(names[a], names[b]) > 0) {
          char *t = names[a];
          names[a] = names[b];
          names[b] = t;
        }
    for (int a = 0; a < n; a++) {
      if (lng) {
        char p[1024];
        struct stat st;
        snprintf(p, sizeof p, "%s/%s", dirs[d], names[a]);
        if (lstat(p, &st) == 0)
          printf("%c%04o %u:%u %8lld %s\n", S_ISDIR(st.st_mode) ? 'd' : S_ISLNK(st.st_mode) ? 'l' : '-',
                 st.st_mode & 07777, st.st_uid, st.st_gid, (long long)st.st_size, names[a]);
      } else {
        printf("%s\n", names[a]);
      }
      free(names[a]);
    }
  }
  return rc;
}

/* ---------------------------------------------------------------- 一个很小的 sh -c */

static int last_status;

/* 切词：处理引号和 $VAR / $?；运算符 ; && || | > >> < 单独成词（前面加 \x01 标记） */
static int lex(const char *s, char **out, int max) {
  int n = 0;
  while (*s && n < max - 1) {
    while (*s == ' ' || *s == '\t' || *s == '\n') s++;
    if (!*s) break;
    char buf[4096];
    int k = 0;
    if (strchr(";|&<>", *s)) {
      buf[k++] = 1;
      buf[k++] = *s;
      if ((s[0] == '&' && s[1] == '&') || (s[0] == '|' && s[1] == '|') || (s[0] == '>' && s[1] == '>'))
        buf[k++] = *++s;
      s++;
    } else {
      while (*s && !strchr(" \t\n;|&<>", *s) && k < 4000) {
        if (*s == '\'') {
          s++;
          while (*s && *s != '\'') buf[k++] = *s++;
          if (*s) s++;
        } else if (*s == '"' || *s == '$') {
          int q = *s == '"';
          if (q) s++;
          do {
            if (*s == '$') {
              s++;
              if (*s == '?') {
                k += snprintf(buf + k, 32, "%d", last_status);
                s++;
              } else {
                char name[256];
                int m = 0;
                while ((*s == '_' || (*s >= 'A' && *s <= 'Z') || (*s >= 'a' && *s <= 'z') || (*s >= '0' && *s <= '9')) && m < 255)
                  name[m++] = *s++;
                name[m] = 0;
                const char *v = getenv(name);
                if (v)
                  while (*v && k < 4000) buf[k++] = *v++;
              }
            } else if (q && *s && *s != '"') {
              buf[k++] = *s++;
            }
          } while (q && *s && *s != '"');
          if (q && *s) s++;
        } else {
          buf[k++] = *s++;
        }
      }
    }
    buf[k] = 0;
    out[n++] = strdup(buf);
  }
  out[n] = 0;
  return n;
}

static int is_op(const char *w, const char *op) { return w[0] == 1 && strcmp(w + 1, op) == 0; }

/* 跑一条管道线 words[0..n)：a | b | c，每段可以有 > >> < */
static int run_pipeline(char **w, int n) {
  int start = 0, in = -1, status = 0;
  pid_t pids[16];
  int np = 0;
  for (int i = 0; i <= n; i++) {
    if (i < n && !is_op(w[i], "|")) continue;
    int pfd[2] = {-1, -1};
    if (i < n && pipe(pfd) < 0) return 127;
    char *argv[256];
    int ac = 0;
    char *rin = 0, *rout = 0;
    int app = 0;
    for (int j = start; j < i; j++) {
      if (is_op(w[j], ">") || is_op(w[j], ">>")) {
        app = is_op(w[j], ">>");
        if (j + 1 < i) rout = w[++j];
      } else if (is_op(w[j], "<")) {
        if (j + 1 < i) rin = w[++j];
      } else if (ac < 255) {
        argv[ac++] = w[j];
      }
    }
    argv[ac] = 0;
    if (ac > 0 && strcmp(argv[0], "cd") == 0) {
      status = chdir(ac > 1 ? argv[1] : "/") ? 1 : 0;
    } else if (ac > 0 && strcmp(argv[0], "export") == 0) {
      for (int a = 1; a < ac; a++) putenv(argv[a]);
    } else if (ac > 0) {
      pid_t p = fork();
      if (p < 0) {
        perror("sh: fork");
        return 127;
      }
      if (p == 0) {
        if (in >= 0) dup2(in, 0), close(in);
        if (pfd[1] >= 0) dup2(pfd[1], 1), close(pfd[1]), close(pfd[0]);
        if (rin) {
          int fd = open(rin, O_RDONLY);
          if (fd < 0) {
            fprintf(stderr, "sh: %s: %s\n", rin, strerror(errno));
            _exit(1);
          }
          dup2(fd, 0), close(fd);
        }
        if (rout) {
          int fd = open(rout, O_WRONLY | O_CREAT | (app ? O_APPEND : O_TRUNC), 0644);
          if (fd < 0) {
            fprintf(stderr, "sh: %s: %s\n", rout, strerror(errno));
            _exit(1);
          }
          dup2(fd, 1), close(fd);
        }
        execvp(argv[0], argv);
        fprintf(stderr, "sh: %s: %s\n", argv[0], strerror(errno));
        _exit(errno == ENOENT ? 127 : 126);
      }
      if (np < 16) pids[np++] = p;
    }
    if (in >= 0) close(in);
    if (pfd[1] >= 0) close(pfd[1]);
    in = pfd[0];
    start = i + 1;
  }
  for (int k = 0; k < np; k++) {
    int st = 0;
    if (waitpid(pids[k], &st, 0) == pids[k])
      status = WIFEXITED(st) ? WEXITSTATUS(st) : 128 + WTERMSIG(st);
  }
  return status;
}

/* 按顶层的 ; && || 切成几段（引号里的不算），每段执行前才切词，$? 是上一段的状态 */
static int sh_c(const char *line) {
  const char *p = line;
  int skip = 0;
  while (*p) {
    const char *s = p;
    char q = 0;
    while (*p) {
      if (q) {
        if (*p == q) q = 0;
      } else if (*p == '\'' || *p == '"') {
        q = *p;
      } else if (*p == ';' || (p[0] == '&' && p[1] == '&') || (p[0] == '|' && p[1] == '|')) {
        break;
      }
      p++;
    }
    char seg[8192];
    size_t len = (size_t)(p - s) < sizeof seg - 1 ? (size_t)(p - s) : sizeof seg - 1;
    memcpy(seg, s, len);
    seg[len] = 0;
    int and = p[0] == '&', or = p[0] == '|';
    p += *p == ';' ? 1 : (and || or) ? 2 : 0;
    if (!skip) {
      char *w[1024];
      int n = lex(seg, w, 1024);
      if (n >= 1 && strcmp(w[0], "exit") == 0) exit(n > 1 ? atoi(w[1]) : last_status);
      if (n > 0) last_status = run_pipeline(w, n);
    }
    skip = (and && last_status != 0) || (or && last_status == 0);
  }
  return last_status;
}

/* ---------------------------------------------------------------- */

static int cmd_main(int argc, char **argv) {
  const char *c = strrchr(argv[0], '/') ? strrchr(argv[0], '/') + 1 : argv[0];
  if (!strcmp(c, "echo")) {
    for (int i = 1; i < argc; i++) printf("%s%s", argv[i], i + 1 < argc ? " " : "");
    printf("\n");
    return 0;
  }
  if (!strcmp(c, "cat")) {
    int rc = 0;
    if (argc == 1) return cat_fd(0);
    for (int i = 1; i < argc; i++) {
      int fd = open(argv[i], O_RDONLY);
      if (fd < 0) {
        fprintf(stderr, "cat: %s: %s\n", argv[i], strerror(errno));
        rc = 1;
        continue;
      }
      rc |= cat_fd(fd);
      close(fd);
    }
    return rc;
  }
  if (!strcmp(c, "ls")) return do_ls(argc, argv);
  if (!strcmp(c, "pwd")) {
    char b[1024];
    puts(getcwd(b, sizeof b) ? b : "?");
    return 0;
  }
  if (!strcmp(c, "env")) {
    extern char **environ;
    for (char **e = environ; *e; e++) puts(*e);
    return 0;
  }
  if (!strcmp(c, "id")) {
    printf("uid=%u gid=%u\n", getuid(), getgid());
    return 0;
  }
  if (!strcmp(c, "true")) return 0;
  if (!strcmp(c, "false")) return 1;
  if (!strcmp(c, "exit")) return argc > 1 ? atoi(argv[1]) : 0;
  if (!strcmp(c, "sleep")) {
    struct timespec t = {argc > 1 ? atoi(argv[1]) : 1, 0};
    nanosleep(&t, 0);
    return 0;
  }
  if (!strcmp(c, "uname")) {
    struct utsname u;
    uname(&u);
    printf("%s %s %s\n", u.sysname, u.nodename, u.machine);
    return 0;
  }
  if (!strcmp(c, "mkdir")) {
    for (int i = 1; i < argc; i++)
      if (mkdir(argv[i], 0755) < 0) return fprintf(stderr, "mkdir: %s: %s\n", argv[i], strerror(errno)), 1;
    return 0;
  }
  if (!strcmp(c, "rm")) {
    for (int i = 1; i < argc; i++)
      if (unlink(argv[i]) < 0 && rmdir(argv[i]) < 0) return fprintf(stderr, "rm: %s: %s\n", argv[i], strerror(errno)), 1;
    return 0;
  }
  if (!strcmp(c, "write") || !strcmp(c, "append")) {
    if (argc < 3) return 2;
    int fd = open(argv[1], O_WRONLY | O_CREAT | (c[0] == 'a' ? O_APPEND : O_TRUNC), 0644);
    if (fd < 0) return fprintf(stderr, "%s: %s: %s\n", c, argv[1], strerror(errno)), 1;
    int bad = write(fd, argv[2], strlen(argv[2])) < 0 || write(fd, "\n", 1) != 1;
    return close(fd) != 0 || bad;
  }
  if (!strcmp(c, "stat")) {
    struct stat st;
    if (argc < 2 || stat(argv[1], &st) < 0) return 1;
    printf("%s: mode=%o uid=%u size=%lld\n", argv[1], st.st_mode, st.st_uid, (long long)st.st_size);
    return 0;
  }
  if (!strcmp(c, "sh")) {
    if (argc >= 3 && !strcmp(argv[1], "-c")) return sh_c(argv[2]);
    fprintf(stderr, "sh: only sh -c is supported\n");
    return 2;
  }
  if (!strcmp(c, "ocibox") && argc > 1) return cmd_main(argc - 1, argv + 1);
  /* hello */
  printf("hello from %s:", c);
  for (int i = 1; i < argc; i++) printf(" %s", argv[i]);
  printf("\n");
  const char *g = getenv("GREETING");
  if (g) printf("GREETING=%s\n", g);
  char b[1024];
  printf("cwd=%s\n", getcwd(b, sizeof b) ? b : "?");
  fflush(stdout);
  fprintf(stderr, "this line goes to stderr\n");
  return argc > 2 ? atoi(argv[2]) : 0;
}

int main(int argc, char **argv) {
  setvbuf(stdout, 0, _IOLBF, 0);
  return cmd_main(argc, argv);
}
