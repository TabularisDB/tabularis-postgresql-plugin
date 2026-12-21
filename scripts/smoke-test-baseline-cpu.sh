#!/usr/bin/env bash
# Make a TLS connection with the plugin binary on an emulated Sandy Bridge
# CPU (AVX, no AVX2/BMI2). It catches a build that needs a newer CPU than
# baseline x86-64 (#244).
#
# The TLS handshake is the part that matters: the crypto library's C code
# runs only once a connection negotiates TLS, so `initialize` alone passes
# even on a binary that crashes as soon as it connects.
#
# Needs: docker, qemu-user (qemu-x86_64), jq. Usage: $0 <plugin-binary>
set -euo pipefail

BIN=$(realpath "$1")
CONTAINER=baseline-cpu-pg
PORT=54329
SYSROOT=$(mktemp -d)

cleanup() {
  docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
  rm -rf "$SYSROOT"
}
trap cleanup EXIT
cleanup
mkdir -p "$SYSROOT"

# ubuntu-26.04 runners ship glibc built for x86-64-v3, which refuses to start
# on the emulated CPU. Debian's glibc is baseline x86-64, so the emulated run
# loads that instead and only the plugin binary is under test.
sysroot_id=$(docker create debian:trixie-slim)
docker export "$sysroot_id" | tar -x -C "$SYSROOT"
docker rm "$sysroot_id" >/dev/null

# The postgres image ships a self-signed snakeoil cert, which is enough for
# sslmode=require.
docker run -d --name "$CONTAINER" -p "127.0.0.1:$PORT:5432" \
  -e POSTGRES_PASSWORD=password postgres:17 \
  -c ssl=on \
  -c ssl_cert_file=/etc/ssl/certs/ssl-cert-snakeoil.pem \
  -c ssl_key_file=/etc/ssl/private/ssl-cert-snakeoil.key >/dev/null

# The image's init server listens only on the Unix socket, so a TCP check
# waits for the real server.
for _ in $(seq 1 60); do
  docker exec "$CONTAINER" pg_isready -q -h 127.0.0.1 && break
  sleep 1
done

REQUEST=$(jq -cn --argjson port "$PORT" '{
  jsonrpc: "2.0", method: "test_connection", id: 1,
  params: {params: {host: "127.0.0.1", port: $port, database: "postgres",
    username: "postgres", password: "password", ssl_mode: "require"}}
}')

check() {
  local label=$1 response status
  shift
  status=0
  response=$(echo "$REQUEST" | "$@" "$BIN" 2>&1) || status=$?
  echo "$label (exit $status): $response"
  if [ "$status" -ne 0 ] || ! echo "$response" | jq -e 'has("error") | not' >/dev/null 2>&1; then
    echo "::error::TLS test_connection failed on $label"
    exit 1
  fi
}

# The native run proves the environment works, so a failure under emulation
# is down to the CPU.
check "native CPU" env
check "emulated Sandy Bridge CPU" qemu-x86_64 -cpu SandyBridge -L "$SYSROOT"
