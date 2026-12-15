#!/bin/sh
set -eu

backup_command=${BACKUP_COMMAND:-/usr/local/bin/postgres-backup.sh}
child_pid=
child_kind=

cleanup_private_key() {
	case "${PGSSLKEY:-}" in
		/tmp/noxa-pgpass/client.key) rm -f "$PGSSLKEY" ;;
	esac
}

stop() {
	status=0
	if [ -n "$child_pid" ]; then
		# Stopping while idle is clean; stopping a running backup is a failure.
		[ "$child_kind" = backup ] && status=143
		kill -TERM "$child_pid" 2>/dev/null || true
		wait "$child_pid" 2>/dev/null || true
	fi
	cleanup_private_key
	exit "$status"
}
trap stop INT TERM

run_backup() {
	"$backup_command" &
	# One command, so a trap never sees the new PID with the old kind.
	child_pid=$! child_kind='backup'
	if ! wait "$child_pid"; then
		child_pid='' child_kind=''
		return 1
	fi
	child_pid='' child_kind=''
}

if [ "${BACKUP_RUN_ONCE:-0}" = 1 ]; then
	run_backup
	cleanup_private_key
	exit 0
fi

next_delay() {
	if [ -n "${BACKUP_DELAY_SECONDS:-}" ]; then
		printf '%s\n' "$BACKUP_DELAY_SECONDS"
		return
	fi

	hour=$(date -u +%H)
	minute=$(date -u +%M)
	second=$(date -u +%S)
	hour=${hour#0}
	minute=${minute#0}
	second=${second#0}
	now=$((hour * 3600 + minute * 60 + second))
	target=$((2 * 3600 + 15 * 60))
	if [ "$now" -lt "$target" ]; then
		printf '%s\n' $((target - now))
	else
		printf '%s\n' $((24 * 3600 - now + target))
	fi
}

while :; do
	delay=$(next_delay)
	sleep "$delay" &
	child_pid=$! child_kind='sleep'
	if ! wait "$child_pid"; then
		exit 1
	fi
	child_pid=
	run_backup
done
