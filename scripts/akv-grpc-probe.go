// akv-grpc-probe：只用 Go 标准库的 gRPC 小客户端（net/http 的 HTTP/2、compress/gzip，手写 protobuf），
// 测 etcdctl 不会用到的 gRPC 特性：gzip 压缩的请求和回答、watch 的分片（fragment）。
// akv 和 etcd 都能打，akv-ext-test.sh 用它对照两边。
//
//	go run scripts/akv-grpc-probe.go put-gzip  ENDPOINT KEY VALUE   # gzip 压缩的 Put
//	go run scripts/akv-grpc-probe.go range-gzip ENDPOINT KEY        # gzip 压缩的 Range，打印值
//	go run scripts/akv-grpc-probe.go watch-fragment ENDPOINT PREFIX REV N  # 带 fragment 的 watch，收 N 个事件
//
// ENDPOINT 是 host:port（明文 h2c）。
package main

import (
	"bytes"
	"compress/gzip"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"strconv"
	"time"
)

func varint(b []byte, v uint64) []byte {
	for v >= 0x80 {
		b = append(b, byte(v)|0x80)
		v >>= 7
	}
	return append(b, byte(v))
}

func fbytes(b []byte, f int, v []byte) []byte {
	b = varint(b, uint64(f<<3|2))
	b = varint(b, uint64(len(v)))
	return append(b, v...)
}

func fint(b []byte, f int, v uint64) []byte {
	b = varint(b, uint64(f<<3))
	return varint(b, v)
}

// 把一条 protobuf 消息按字段号拆开（只要顶层：varint 和长度前缀）
func fields(m []byte) map[int][][]byte {
	out := map[int][][]byte{}
	for len(m) > 0 {
		k, n := binary.Uvarint(m)
		m = m[n:]
		f, t := int(k>>3), k&7
		switch t {
		case 0:
			v, n := binary.Uvarint(m)
			m = m[n:]
			out[f] = append(out[f], []byte(strconv.FormatUint(v, 10)))
		case 2:
			l, n := binary.Uvarint(m)
			m = m[n:]
			out[f] = append(out[f], m[:l])
			m = m[l:]
		default:
			panic("unexpected wire type")
		}
	}
	return out
}

func gz(m []byte) []byte {
	var b bytes.Buffer
	w := gzip.NewWriter(&b)
	w.Write(m)
	w.Close()
	return b.Bytes()
}

func frame(m []byte, compress bool) []byte {
	flag := byte(0)
	if compress {
		m = gz(m)
		flag = 1
	}
	h := make([]byte, 5)
	h[0] = flag
	binary.BigEndian.PutUint32(h[1:], uint32(len(m)))
	return append(h, m...)
}

func client() *http.Client {
	var p http.Protocols
	p.SetUnencryptedHTTP2(true)
	return &http.Client{Transport: &http.Transport{Protocols: &p}, Timeout: 20 * time.Second}
}

// 读一条长度前缀的消息（压缩的就解压）
func readMsg(r io.Reader) ([]byte, bool, error) {
	h := make([]byte, 5)
	if _, err := io.ReadFull(r, h); err != nil {
		return nil, false, err
	}
	m := make([]byte, binary.BigEndian.Uint32(h[1:]))
	if _, err := io.ReadFull(r, m); err != nil {
		return nil, false, err
	}
	if h[0] == 1 {
		zr, err := gzip.NewReader(bytes.NewReader(m))
		if err != nil {
			return nil, true, err
		}
		m, err = io.ReadAll(zr)
		return m, true, err
	}
	return m, false, nil
}

func unary(ep, path string, msg []byte) ([]byte, string) {
	req, _ := http.NewRequest("POST", "http://"+ep+path, bytes.NewReader(frame(msg, true)))
	req.Header.Set("content-type", "application/grpc")
	req.Header.Set("grpc-encoding", "gzip")
	req.Header.Set("grpc-accept-encoding", "gzip")
	req.Header.Set("te", "trailers")
	resp, err := client().Do(req)
	if err != nil {
		fmt.Println("error:", err)
		os.Exit(1)
	}
	defer resp.Body.Close()
	m, compressed, err := readMsg(resp.Body)
	io.Copy(io.Discard, resp.Body)
	st := resp.Trailer.Get("grpc-status")
	if st == "" {
		st = resp.Header.Get("grpc-status")
	}
	if st != "0" {
		msg := resp.Trailer.Get("grpc-message")
		if msg == "" {
			msg = resp.Header.Get("grpc-message")
		}
		fmt.Printf("grpc-status %s: %s\n", st, msg)
		os.Exit(1)
	}
	if err != nil && !errors.Is(err, io.EOF) {
		fmt.Println("error:", err)
		os.Exit(1)
	}
	return m, fmt.Sprintf("encoding=%s compressed=%v", resp.Header.Get("grpc-encoding"), compressed)
}

func main() {
	a := os.Args[1:]
	switch a[0] {
	case "put-gzip":
		var m []byte
		m = fbytes(m, 1, []byte(a[2]))
		m = fbytes(m, 2, []byte(a[3]))
		r, how := unary(a[1], "/etcdserverpb.KV/Put", m)
		h := fields(fields(r)[1][0])
		fmt.Printf("put ok revision=%s %s\n", h[3][0], how)
	case "range-gzip":
		m := fbytes(nil, 1, []byte(a[2]))
		r, how := unary(a[1], "/etcdserverpb.KV/Range", m)
		kvs := fields(r)[2]
		if len(kvs) == 0 {
			fmt.Println("not found", how)
			return
		}
		fmt.Printf("value=%s %s\n", fields(kvs[0])[5][0], how)
	case "watch-fragment":
		ep, prefix := a[1], []byte(a[2])
		rev, _ := strconv.ParseUint(a[3], 10, 64)
		want, _ := strconv.Atoi(a[4])
		end := append([]byte{}, prefix...)
		end[len(end)-1]++
		var c []byte
		c = fbytes(c, 1, prefix)
		c = fbytes(c, 2, end)
		c = fint(c, 3, rev)
		c = fint(c, 8, 1) // fragment
		pr, pw := io.Pipe()
		req, _ := http.NewRequest("POST", "http://"+ep+"/etcdserverpb.Watch/Watch", pr)
		req.Header.Set("content-type", "application/grpc")
		req.Header.Set("te", "trailers")
		go func() { pw.Write(frame(fbytes(nil, 1, c), false)) }()
		resp, err := client().Do(req)
		if err != nil {
			fmt.Println("error:", err)
			os.Exit(1)
		}
		events, frags, msgs := 0, 0, 0
		for events < want {
			m, _, err := readMsg(resp.Body)
			if err != nil {
				fmt.Println("error:", err)
				os.Exit(1)
			}
			f := fields(m)
			n := len(f[11])
			if n == 0 {
				continue // created
			}
			msgs++
			events += n
			if len(f[7]) > 0 && string(f[7][0]) == "1" {
				frags++
			}
		}
		pw.Close()
		resp.Body.Close()
		fmt.Printf("events=%d responses=%d fragmented=%d\n", events, msgs, frags)
	default:
		fmt.Println("unknown command")
		os.Exit(2)
	}
}
