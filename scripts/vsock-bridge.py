#!/usr/bin/env python3
"""把宿主机上的 AF_VSOCK 端口转到 akd 的节点网关（TCP），给 AK_LINK=vsock 的内核节点用。

用法：scripts/vsock-bridge.py --port 7001 --to 127.0.0.1:7000
每来一条 vsock 连接（guest 内核连宿主机 CID 2 的这个端口），就开一条到网关的 TCP 连接，双向转发字节。
需要 Linux 的 vhost_vsock 模块（/dev/vhost-vsock）。
"""
import argparse
import socket
import sys
import threading


def pump(a, b):
    try:
        while True:
            d = a.recv(65536)
            if not d:
                break
            b.sendall(d)
    except OSError:
        pass
    finally:
        for s in (a, b):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=7001)
    ap.add_argument("--to", default="127.0.0.1:7000")
    args = ap.parse_args()
    host, port = args.to.rsplit(":", 1)
    if not hasattr(socket, "AF_VSOCK"):
        sys.exit("this Python has no AF_VSOCK")
    ls = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
    ls.bind((socket.VMADDR_CID_ANY, args.port))
    ls.listen(16)
    print(f"[vsock-bridge] vsock port {args.port} -> tcp {args.to}", flush=True)
    while True:
        c, (cid, cport) = ls.accept()
        print(f"[vsock-bridge] connection from cid {cid} port {cport}", flush=True)
        try:
            t = socket.create_connection((host, int(port)))
        except OSError as e:
            print(f"[vsock-bridge] gateway: {e}", flush=True)
            c.close()
            continue
        threading.Thread(target=pump, args=(c, t), daemon=True).start()
        threading.Thread(target=pump, args=(t, c), daemon=True).start()


if __name__ == "__main__":
    main()
