#!/usr/bin/env bash
# Runs the chat test of the desktop client against a real server in Docker.
#
#   scripts/live-client-test.sh <server image>
#
# Everything it starts is named noxa-live-* and is removed again.
set -euo pipefail

image=${1:?usage: live-client-test.sh <server image>}
root=$(cd "$(dirname "$0")/.." && pwd)
name="noxa-live-$$"
tcp=${NOXA_LIVE_PORT:-24333}
file=$((tcp + 3))
password=$(od -An -tx1 -N16 /dev/urandom | tr -d ' \n')
# Git Bash must not rewrite the paths inside the containers.
export MSYS_NO_PATHCONV=1

cleanup() {
	docker rm -fv "$name" "$name-tool" "$name-db" >/dev/null 2>&1 || true
	docker volume rm "$name-data" >/dev/null 2>&1 || true
	docker network rm "$name" >/dev/null 2>&1 || true
}
trap cleanup EXIT

docker network create "$name" >/dev/null
docker volume create "$name-data" >/dev/null
docker run -d --name "$name-db" --network "$name" -e POSTGRES_USER=noxa \
	-e POSTGRES_PASSWORD="$password" -e POSTGRES_DB=noxa postgres:16-alpine >/dev/null
for _ in $(seq 60); do
	# Over TCP, because the start of the image runs a first server on the socket.
	docker exec "$name-db" pg_isready -q -h 127.0.0.1 -U noxa && break
	sleep 1
done

options=(--network "$name" -v "$name-data:/data"
	-e NOXA_DEV_MODE=true
	-e NOXA_CHAT_RATE_MSGS=100
	-e "NOXA_DATABASE_URL=postgres://noxa:$password@$name-db:5432/noxa?sslmode=disable"
	-e NOXA_CHAT_MASTER_KEY_FILE=/data/keys/chat_master.key
	-e NOXA_PII_KEY_FILE=/data/keys/pii.key
	-e NOXA_TLS_DIR=/data/tls
	-e NOXA_FILE_ROOT=/data/files
	-e NOXA_RECORDING_DIR=/data/recordings
	-e "NOXA_TCP_ADDR=:$tcp"
	-e "NOXA_FILE_ADDR=:$file")

docker run --rm --name "$name-tool" "${options[@]}" "$image" /out/migrate
for user in live-owner live-peer; do
	printf '%s\n' "$password" |
		docker run --rm -i --name "$name-tool" "${options[@]}" "$image" /out/adduser -nickname "$user" -password-stdin |
		tee "/dev/stderr" | sed -n 's/^unique_id: //p' >"${TMPDIR:-/tmp}/$name-$user"
done
owner=$(cat "${TMPDIR:-/tmp}/$name-live-owner")
rm -f "${TMPDIR:-/tmp}/$name-live-owner" "${TMPDIR:-/tmp}/$name-live-peer"
docker run --rm --name "$name-tool" "${options[@]}" "$image" /out/role-setup -owner-uid "$owner" \
	-activate -confirm ACTIVATE-ROLES-V1 -chat-master-key-file /data/keys/chat_master.key
docker run -d --name "$name" "${options[@]}" \
	-p "127.0.0.1:$tcp:$tcp" -p "127.0.0.1:$tcp:$tcp/udp" -p "127.0.0.1:$file:$file" \
	"$image" >/dev/null
for _ in $(seq 60); do
	docker exec "$name" wget -qO- http://127.0.0.1:12337/healthz >/dev/null 2>&1 && break
	sleep 1
done

cd "$root/rust"
if ! NOXA_LIVE_ADDR="127.0.0.1:$tcp" NOXA_LIVE_PASSWORD="$password" \
	${CARGO:-cargo} test -p noxa-cmd-client --lib live_server -- --nocapture; then
	docker logs --tail 60 "$name"
	exit 1
fi
