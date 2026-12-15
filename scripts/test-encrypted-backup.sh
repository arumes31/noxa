#!/bin/sh
set -eu
repo=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
work=$(mktemp -d /tmp/noxa-backup-test.XXXXXX)
trap 'rm -rf "$work"' EXIT HUP INT TERM
mkdir "$work/keys" "$work/out" "$work/bin" "$work/restored"
age-keygen -o "$work/identity" 2>/dev/null
age-keygen -y "$work/identity" > "$work/recipients"
printf 'test pii key' > "$work/keys/pii.key"
printf 'test complete key ring' > "$work/keys/chat_master.key"
cat > "$work/bin/pg_dump" <<'DUMP'
#!/bin/sh
[ "${FAIL_DUMP:-0}" = 0 ] || exit 1
for arg in "$@"; do case "$arg" in --file=*) printf 'test database payload' > "${arg#--file=}";; esac; done
if [ "${ROTATE_KEYS:-0}" = 1 ]; then printf 'changed ring' > "$BACKUP_KEYS_DIR/chat_master.key"; fi
DUMP
chmod +x "$work/bin/pg_dump"
export PATH="$work/bin:$PATH" BACKUP_DIR="$work/out" BACKUP_KEYS_DIR="$work/keys"
export BACKUP_STAGING_DIR=/dev/shm BACKUP_AGE_RECIPIENTS_FILE="$work/recipients"
export PGHOST=localhost PGPORT=5432 PGUSER=test PGDATABASE=test
sh "$repo/scripts/postgres-backup.sh"
archive=$(find "$work/out" -type f -name '*.tar.gz.age')
[ -n "$archive" ]
age -d -i "$work/identity" -o "$work/restored.tar.gz" "$archive"
tar -xzf "$work/restored.tar.gz" -C "$work/restored"
cmp "$work/keys/pii.key" "$work/restored/keys/pii.key"
cmp "$work/keys/chat_master.key" "$work/restored/keys/chat_master.key"
[ "$(cat "$work/restored/database.dump")" = 'test database payload' ]
[ "$(find "$work/out" -type f | wc -l)" -eq 1 ]
# Failures must not publish another backup or retain plaintext in the target.
if FAIL_DUMP=1 sh "$repo/scripts/postgres-backup.sh"; then exit 1; fi
if ROTATE_KEYS=1 sh "$repo/scripts/postgres-backup.sh"; then exit 1; fi
if BACKUP_AGE_RECIPIENTS_FILE="$work/missing" sh "$repo/scripts/postgres-backup.sh"; then exit 1; fi
[ "$(find "$work/out" -type f | wc -l)" -eq 1 ]
[ -z "$(find /dev/shm -maxdepth 1 -type d -name 'noxa-backup.??????')" ]
# A failed remote upload must not let retention delete the archives that never
# reached the remote; the next run uploads them and only then prunes.
touch -d '2000-01-01 00:00:00' "$archive"
export RCLONE_CONFIG="$work/rclone.conf"
: > "$RCLONE_CONFIG"
if BACKUP_REMOTE=unconfigured:noxa sh "$repo/scripts/postgres-backup.sh" 2>/dev/null; then exit 1; fi
[ -f "$archive" ]
[ "$(find "$work/out" -type f | wc -l)" -eq 2 ]
BACKUP_REMOTE="$work/remote/" sh "$repo/scripts/postgres-backup.sh"
[ "$(find "$work/remote" -type f -name '*.tar.gz.age' | wc -l)" -eq 3 ]
[ -f "$work/remote/$(basename "$archive")" ]
[ ! -e "$archive" ]
[ "$(find "$work/out" -type f | wc -l)" -eq 2 ]
# Without a remote, retention still prunes by age alone.
for file in "$work/out"/*.tar.gz.age; do touch -d '2000-01-01 00:00:00' "$file"; done
sh "$repo/scripts/postgres-backup.sh"
[ "$(find "$work/out" -type f | wc -l)" -eq 1 ]
printf 'encrypted backup round-trip, failure boundaries and offsite retry passed\n'
