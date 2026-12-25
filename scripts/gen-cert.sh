#!/usr/bin/env bash
# 给 akd 的 HTTPS 生成一套自签名 CA 和服务端证书（需要 openssl）。
#   scripts/gen-cert.sh DIR [主机名或 IP ...]    默认 127.0.0.1 和 localhost
# 生成 DIR/ca.crt（给 kubeconfig 的 certificate-authority）、DIR/server.crt、DIR/server.key。
set -euo pipefail
DIR=${1:?usage: gen-cert.sh DIR [host ...]}
shift || true
HOSTS=("$@")
[[ ${#HOSTS[@]} -eq 0 ]] && HOSTS=(127.0.0.1 localhost)
mkdir -p "$DIR"
SAN=""
for h in "${HOSTS[@]}"; do
  if [[ $h =~ ^[0-9.]+$ || $h == *:* ]]; then SAN+="IP:$h,"; else SAN+="DNS:$h,"; fi
done
SAN=${SAN%,}
umask 077
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 3650 \
  -subj "/CN=agent-kernel-ca" -keyout "$DIR/ca.key" -out "$DIR/ca.crt" 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -subj "/CN=akd" -keyout "$DIR/server.key" -out "$DIR/server.csr" 2>/dev/null
printf 'subjectAltName=%s\nextendedKeyUsage=serverAuth\n' "$SAN" > "$DIR/ext.cnf"
openssl x509 -req -in "$DIR/server.csr" -CA "$DIR/ca.crt" -CAkey "$DIR/ca.key" -CAcreateserial \
  -days 825 -extfile "$DIR/ext.cnf" -out "$DIR/server.crt" 2>/dev/null
rm -f "$DIR/server.csr" "$DIR/ext.cnf" "$DIR/ca.srl"
echo "wrote $DIR/ca.crt $DIR/server.crt $DIR/server.key (SAN: $SAN)"
