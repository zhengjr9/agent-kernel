#!/usr/bin/env bash
# 内核的符号表：scripts/kernel-syms.sh <内核映像> <输出文件>
# 第一行 AKSYMS1，之后每行“地址 名字”（nm -n -C，只要代码符号，按地址排好）。经 QEMU 的 -initrd 交给内核
# （run-node.sh 自动做），崩溃时回溯和崩溃记录带函数名（crash.rs）。没有 nm 时什么也不做、返回 1。
set -euo pipefail
command -v nm >/dev/null || exit 1
{
  echo AKSYMS1
  nm -n -C --defined-only "$1" | awk '$2 ~ /^[tTwW]$/ { a = $1; $1 = ""; $2 = ""; sub(/^ +/, ""); print a, $0 }'
} >"$2.tmp"
mv "$2.tmp" "$2"
