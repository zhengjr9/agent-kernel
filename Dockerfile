# syntax=docker/dockerfile:1
# 三个镜像目标：
#   controller —— akd（API server + 调度器 + 控制器 + 节点网关）和 akctl
#   node       —— QEMU + ak-kernel，启动一个内核节点并连到控制面
#   akv        —— etcd 风格的复制键值存储（参数和 etcd 一样）
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN rustup target add x86_64-unknown-none \
 && cargo build --release --locked -p ak-controller -p ak-node-sim -p ak-kv \
 && cd kernel && cargo build --release --locked

FROM debian:bookworm-slim AS controller
COPY --from=build /src/target/release/akd /src/target/release/akctl /usr/local/bin/
# CronJob 的 spec.timeZone 读 IANA 时区库
COPY --from=build /usr/share/zoneinfo /usr/share/zoneinfo
EXPOSE 7000 8080 6443
ENTRYPOINT ["akd", "--nodes", "0.0.0.0:7000", "--api", "0.0.0.0:8080"]

FROM debian:bookworm-slim AS node
RUN apt-get update \
 && apt-get install -y --no-install-recommends qemu-system-x86 \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/kernel/target/x86_64-unknown-none/release/ak-kernel /opt/ak/ak-kernel
COPY scripts/run-node.sh /opt/ak/run-node.sh
# 跨宿主机 Pod 网络：没有控制面的宿主机上跑 ak-podnet 当这台机器的交换机
COPY --from=build /src/target/release/ak-podnet /usr/local/bin/
ENV AK_KERNEL=/opt/ak/ak-kernel AK_LOGDIR=/var/log/ak AK_CONSOLE=stdio
ENTRYPOINT ["/opt/ak/run-node.sh"]
# 参数：<节点名> <控制面地址:端口>
CMD ["node-1", "controller:7000"]

FROM debian:bookworm-slim AS akv
COPY --from=build /src/target/release/akv /src/target/release/akv-bench /usr/local/bin/
EXPOSE 2379 2380
ENTRYPOINT ["akv"]
CMD ["--name", "1", "--data-dir", "/var/lib/akv", "--listen-client-urls", "http://0.0.0.0:2379", "--listen-peer-urls", "http://0.0.0.0:2380"]
