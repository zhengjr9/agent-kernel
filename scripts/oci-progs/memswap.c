// 内存测试程序（swap-test.sh）：换出 / 换入、按需分页的文件映射、OOM、oom_score_adj、overcommit。
//   memswap swap <MiB>     分配并写满 <MiB>（每页内容按页号算），读回来校验；fork 的子进程也校验一遍；
//                          （子进程隔 8 页读一页）打印 VmRSS / VmSwap、meminfo 的 SwapTotal / SwapFree、vmstat 的 pswpout / pswpin
//   memswap file <MiB>     写一个 <MiB> 的文件，MAP_PRIVATE 映射：碰之前 Pod 的用量不涨，碰了一半涨一半，
//                          写一页是写时复制（文件不变）
//   memswap hog <MiB>      分配并写满 <MiB>，然后一直睡（OOM 的测试里占着内存）
//   memswap grow <MiB>     每次 4 MiB 一直分配写满到 <MiB>，每块打印一行（节点内存耗尽时被 OOM killer 杀掉）
//   memswap adj <值>       写 /proc/self/oom_score_adj，读回 oom_score_adj 和 oom_score
//   memswap commit <MiB>   mmap 一块私有可写的匿名内存（不碰）：打印 ok 或 ENOMEM，和 overcommit 的设置
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

static long field(const char *path, const char *key) {
    FILE *f = fopen(path, "r");
    if (!f) return -1;
    char line[256];
    long v = -1;
    size_t n = strlen(key);
    while (fgets(line, sizeof line, f)) {
        if (strncmp(line, key, n) == 0) {
            char *p = line + n;
            while (*p == ':' || *p == ' ' || *p == '\t') p++;
            v = strtol(p, NULL, 10);
            break;
        }
    }
    fclose(f);
    return v;
}

static void report(const char *tag) {
    printf("%s: VmRSS=%ld VmSwap=%ld SwapTotal=%ld SwapFree=%ld pswpout=%ld pswpin=%ld used=%ld\n", tag,
           field("/proc/self/status", "VmRSS"), field("/proc/self/status", "VmSwap"),
           field("/proc/meminfo", "SwapTotal"), field("/proc/meminfo", "SwapFree"),
           field("/proc/vmstat", "pswpout "), field("/proc/vmstat", "pswpin "),
           field("/proc/meminfo", "MemTotal") - field("/proc/meminfo", "MemFree"));
    fflush(stdout);
}

static uint64_t pat(size_t page, size_t word) { return (page * 0x9E3779B97F4A7C15ull) ^ (word * 31 + 7); }

static unsigned char *fill(size_t mib) {
    size_t len = mib << 20;
    unsigned char *m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED) {
        printf("mmap %zu MiB failed: %s\n", mib, strerror(errno));
        exit(2);
    }
    for (size_t p = 0; p < len / 4096; p++) {
        uint64_t *w = (uint64_t *)(m + p * 4096);
        for (size_t i = 0; i < 512; i += 64) w[i] = pat(p, i);
    }
    return m;
}

static size_t check_every(unsigned char *m, size_t mib, size_t stride) {
    size_t bad = 0;
    for (size_t p = 0; p < (mib << 20) / 4096; p += stride) {
        uint64_t *w = (uint64_t *)(m + p * 4096);
        for (size_t i = 0; i < 512; i += 64)
            if (w[i] != pat(p, i)) bad++;
    }
    return bad;
}

static size_t check(unsigned char *m, size_t mib) { return check_every(m, mib, 1); }

int main(int argc, char **argv) {
    if (argc < 3) return 1;
    long n = atol(argv[2]);
    if (!strcmp(argv[1], "swap")) {
        unsigned char *m = fill(n);
        report("filled");
        size_t bad = check(m, n);
        printf("verify: %zu bad words\n", bad);
        report("verified");
        pid_t c = fork();
        if (c == 0) {
            // 子进程隔 8 页读一页（全读一遍的话父进程的页最后全都换出去、每页占一个槽，超出 Pod 的份额）
            size_t b = check_every(m, n, 8);
            printf("child verify: %zu bad words\n", b);
            if (fflush(stdout) != 0) {
                // 写不出去（不该发生）：把原因写到 stderr，退出码也说明
                dprintf(2, "child fflush: %s\n", strerror(errno));
                _exit(3);
            }
            _exit(b ? 1 : 0);
        }
        int st = 0;
        waitpid(c, &st, 0);
        printf("child exit %d\n", WIFEXITED(st) ? WEXITSTATUS(st) : 128 + WTERMSIG(st));
        // 子进程走了以后再校验一遍（它读回来的是自己的一份，父进程的交换项还在）
        printf("verify again: %zu bad words\n", check(m, n));
        munmap(m, n << 20);
        report("unmapped");
        return bad ? 1 : 0;
    }
    if (!strcmp(argv[1], "file")) {
        size_t len = n << 20;
        int fd = open("/tmp/mapped.bin", O_RDWR | O_CREAT | O_TRUNC, 0644);
        unsigned char *buf = malloc(1 << 20);
        for (long k = 0; k < n; k++) {
            for (size_t i = 0; i < (1 << 20); i++) buf[i] = (unsigned char)((k * 131 + i / 4096) & 0xff);
            if (write(fd, buf, 1 << 20) != (1 << 20)) return 3;
        }
        free(buf);
        long before = field("/proc/meminfo", "MemTotal") - field("/proc/meminfo", "MemFree");
        unsigned char *m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
        if (m == MAP_FAILED) return 4;
        long mapped = field("/proc/meminfo", "MemTotal") - field("/proc/meminfo", "MemFree");
        size_t bad = 0;
        for (size_t p = 0; p < len / 2 / 4096; p++) {
            size_t k = p * 4096 >> 20;
            if (m[p * 4096] != (unsigned char)((k * 131 + (p % 256)) & 0xff)) bad++;
        }
        long half = field("/proc/meminfo", "MemTotal") - field("/proc/meminfo", "MemFree");
        m[0] = 0xAB;
        unsigned char first = 0;
        pread(fd, &first, 1, 0);
        printf("file: before=%ld mapped=%ld half=%ld bad=%zu cow=%s\n", before, mapped, half, bad,
               m[0] == 0xAB && first == 0 ? "private" : "shared");
        return bad ? 1 : 0;
    }
    if (!strcmp(argv[1], "hog")) {
        fill(n);
        printf("holding %ld MiB\n", n);
        fflush(stdout);
        for (;;) pause();
    }
    if (!strcmp(argv[1], "grow")) {
        for (long got = 4; got <= n; got += 4) {
            fill(4);
            printf("grew to %ld MiB\n", got);
            fflush(stdout);
        }
        printf("grew all %ld MiB\n", n);
        return 0;
    }
    if (!strcmp(argv[1], "adj")) {
        int fd = open("/proc/self/oom_score_adj", O_WRONLY);
        if (fd < 0) {
            printf("open: %s\n", strerror(errno));
            return 1;
        }
        dprintf(fd, "%ld\n", n);
        close(fd);
        printf("oom_score_adj=%ld oom_score=%ld\n", field("/proc/self/oom_score_adj", ""),
               field("/proc/self/oom_score", ""));
        return 0;
    }
    if (!strcmp(argv[1], "commit")) {
        void *m = mmap(NULL, (size_t)n << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        printf("overcommit_memory=%ld commit %ld MiB: %s\n", field("/proc/sys/vm/overcommit_memory", ""), n,
               m == MAP_FAILED ? strerror(errno) : "ok");
        return 0;
    }
    return 1;
}
