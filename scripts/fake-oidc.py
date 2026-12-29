#!/usr/bin/env python3
"""测试用的 OpenID Connect 身份提供方（只用标准库和 openssl 命令）。

  fake-oidc.py serve PORT ISSUER TLS_CERT TLS_KEY SIGN_KEY KID   在 HTTPS 上提供发现文档和 JWKS
  fake-oidc.py mint SIGN_KEY KID CLAIMS_JSON                    用 RS256 签一个 ID 令牌，打印出来

CLAIMS_JSON 里的 exp / iat 写成相对现在的秒数（"+600"）时换成绝对时间。
"""
import base64
import http.server
import json
import ssl
import subprocess
import sys
import time


def b64(b):
    return base64.urlsafe_b64encode(b).rstrip(b"=").decode()


def modulus(key):
    out = subprocess.run(["openssl", "rsa", "-in", key, "-noout", "-modulus"],
                         check=True, capture_output=True, text=True).stdout
    return bytes.fromhex(out.strip().split("=", 1)[1])


def mint(key, kid, claims):
    c = json.loads(claims)
    now = int(time.time())
    for k in ("exp", "iat", "nbf"):
        if isinstance(c.get(k), str) and c[k][:1] in "+-":
            c[k] = now + int(c[k])
    h = b64(json.dumps({"alg": "RS256", "kid": kid, "typ": "JWT"}).encode())
    p = b64(json.dumps(c).encode())
    sig = subprocess.run(["openssl", "dgst", "-sha256", "-sign", key],
                         input=f"{h}.{p}".encode(), check=True, capture_output=True).stdout
    return f"{h}.{p}.{b64(sig)}"


def serve(port, issuer, cert, tkey, skey, kid):
    jwks = json.dumps({"keys": [{"kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid,
                                 "n": b64(modulus(skey)), "e": "AQAB"}]}).encode()
    disco = json.dumps({"issuer": issuer, "jwks_uri": issuer + "/keys",
                        "id_token_signing_alg_values_supported": ["RS256"]}).encode()

    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            body = {"/.well-known/openid-configuration": disco, "/keys": jwks}.get(self.path)
            if body is None:
                self.send_response(404)
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *a):
            sys.stderr.write("[fake-oidc] " + (a[0] % a[1:]) + "\n")

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", int(port)), H)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(cert, tkey)
    srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
    srv.serve_forever()


if __name__ == "__main__":
    if sys.argv[1] == "mint":
        print(mint(sys.argv[2], sys.argv[3], sys.argv[4]))
    else:
        serve(*sys.argv[2:8])
