#!/usr/bin/env bash
# Headless check of the share link with two real engine processes:
# one host (shares a folder) and one client (mirrors it into its index).
# Usage: bash scripts/share-test.sh   (Git Bash on Windows)
set -u
ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT_DIR"
ENGINE="./target/debug/fs-engine.exe"

ROOT=$(mktemp -d)
ROOTW=$(cygpath -w "$ROOT" | sed 's|\\|/|g')
SHARE="$ROOTW/share"
mkdir -p "$ROOT/share"

HOST_DATA="$ROOTW/host-data"
CLIENT_DATA="$ROOTW/client-data"
cat > "$ROOT/host.json" <<EOF
{"role":"host","share_root":"$SHARE","share_port":4757,"pairing_code":"TEST01","drive_name":"TEST"}
EOF
cat > "$ROOT/client.json" <<EOF
{"role":"client","share_port":4757,"control_port":4781,"drive_name":"PEN","sync_interval_secs":2}
EOF

$ENGINE --config "$ROOTW/host.json" --data-dir "$HOST_DATA" > "$ROOT/host.out" 2>&1 &
HOST_PID=$!
for _ in $(seq 1 40); do grep -q . <<<"$(curl -s -m 1 http://127.0.0.1:4757/v1/ping 2>/dev/null)" && break; sleep 0.25; done

echo "--- ping"
curl -s http://127.0.0.1:4757/v1/ping; echo
echo "--- info without code (expect 401)"
curl -s -o /dev/null -w "%{http_code}\n" http://127.0.0.1:4757/v1/info
echo "--- info with code"
curl -s -H "X-Share-Token: TEST01" http://127.0.0.1:4757/v1/info; echo
printf 'hello drive' > "$ROOT/in.txt"
echo "--- write docs/hello.txt"
curl -s -X PUT -H "X-Share-Token: TEST01" --data-binary @"$ROOT/in.txt" "http://127.0.0.1:4757/v1/write?path=docs/hello.txt&mtime=1760000000000"; echo
echo "--- list docs"
curl -s -H "X-Share-Token: TEST01" "http://127.0.0.1:4757/v1/list?path=docs"; echo
echo "--- read back"
curl -s -H "X-Share-Token: TEST01" "http://127.0.0.1:4757/v1/read?path=docs/hello.txt"; echo
echo "--- mkdir"
curl -s -X POST -H "X-Share-Token: TEST01" "http://127.0.0.1:4757/v1/mkdir?path=docs/sub"; echo
echo "--- move"
curl -s -X POST -H "X-Share-Token: TEST01" "http://127.0.0.1:4757/v1/move?from=docs/hello.txt&to=docs/sub/moved.txt"; echo
echo "--- traversal (expect 400)"
curl -s -o /dev/null -w "%{http_code}\n" -H "X-Share-Token: TEST01" "http://127.0.0.1:4757/v1/stat?path=../host.json"

echo "--- start client engine"
$ENGINE --config "$ROOTW/client.json" --data-dir "$CLIENT_DATA" --port 4781 > "$ROOT/client.out" 2>&1 &
CLIENT_PID=$!
RUNTIME="$CLIENT_DATA/engine-runtime.json"
for _ in $(seq 1 40); do [ -f "$RUNTIME" ] && break; sleep 0.25; done
if [ ! -f "$RUNTIME" ]; then echo "CLIENT DID NOT START"; cat "$ROOT/client.out"; kill $HOST_PID 2>/dev/null; exit 1; fi
TOKEN=$(grep -o '"token": *"[^"]*"' "$RUNTIME" | sed 's/.*: *"//;s/"$//')
echo "--- connect client"
curl -s -X POST -H "X-Engine-Token: $TOKEN" -H "Content-Type: application/json" \
  -d '{"url":"http://127.0.0.1:4757","code":"TEST01"}' http://127.0.0.1:4781/connect; echo
sleep 4
echo "--- client status (files count)"
curl -s -H "X-Engine-Token: $TOKEN" http://127.0.0.1:4781/status | grep -o '"files":[0-9]*' | head -1
echo "--- client browse root"
curl -s -H "X-Engine-Token: $TOKEN" "http://127.0.0.1:4781/browse?path=%5C"; echo
echo "--- client browse docs"
curl -s -H "X-Engine-Token: $TOKEN" "http://127.0.0.1:4781/browse?path=%5Cdocs"; echo

echo "--- delete tree on host"
curl -s -X POST -H "X-Share-Token: TEST01" "http://127.0.0.1:4757/v1/delete?path=docs"; echo
sleep 4
echo "--- client status after host delete"
curl -s -H "X-Engine-Token: $TOKEN" http://127.0.0.1:4781/status | grep -o '"files":[0-9]*' | head -1
echo "--- client engine log"
tail -5 "$CLIENT_DATA/logs/engine.log" 2>/dev/null

kill $CLIENT_PID $HOST_PID 2>/dev/null
sleep 0.5
