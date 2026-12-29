/* oci-test.sh 用的动态链接程序：gcc -O2 dyn.c（不加 -static）。ld.so 和 libc.so.6 从这台机器上拷进镜像。 */
#include <dlfcn.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void *t(void *a) { return (void *)((long)a + 1); }

int main(int argc, char **argv) {
  char *s = strdup(argc > 1 ? argv[1] : "dynamic");
  void *r;
  pthread_t th;
  pthread_create(&th, 0, t, (void *)41);
  pthread_join(th, &r);
  printf("dynamically linked: %s, libc says %s, thread returned %ld\n", s, getenv("GREETING") ? getenv("GREETING") : "-", (long)r);
  free(s);
  return 0;
}
