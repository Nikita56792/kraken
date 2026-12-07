#!/bin/sh
# Mounts a Kraken store as a read-write volume via the NFS-loopback front-end (no kext, no sudo).
#   nfs/kraken-mount.sh <store> [mountpoint=~/KrakenVol] [port=11111]
#   nfs/kraken-mount.sh --umount [mountpoint]
# Env: KRAKEN_PROFILE=max|balanced|eco|auto (default balanced), KRAKEN_SEAL_AFTER=secs (default 1)
set -e
DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/target/release/kraken-nfs"
trim_slash() {
  p="$1"
  while [ "$p" != "/" ] && [ "${p%/}" != "$p" ]; do
    p="${p%/}"
  done
  printf '%s' "$p"
}
is_kraken_pid() {
  [ -n "$1" ] || return 1
  kill -0 "$1" 2>/dev/null || return 1
  case "$(ps -p "$1" -o comm= 2>/dev/null || true)" in
    *kraken-nfs*) return 0 ;;
    *) return 1 ;;
  esac
}
kraken_pid_on_port() {
  pids=$(lsof -nP -t -iTCP:"$1" -sTCP:LISTEN 2>/dev/null || true)
  for p in $pids; do
    if is_kraken_pid "$p"; then
      printf '%s' "$p"
      return 0
    fi
  done
  return 1
}
wait_pid_exit() {
  wpid="$1"
  w=0
  while [ "$w" -lt 150 ]; do
    kill -0 "$wpid" 2>/dev/null || return 0
    sleep 0.1
    w=$((w + 1))
  done
  return 1
}
if [ "$1" = "--umount" ]; then
  MNT="$(trim_slash "${2:-$HOME/KrakenVol}")"
  # Stop only the server behind this mountpoint: its PID/port are recorded at mount time in
  # sibling files "<mountpoint>.kraken-pid" / "<mountpoint>.kraken-port".
  PID=$(cat "$MNT.kraken-pid" 2>/dev/null || true)
  PORT=$(cat "$MNT.kraken-port" 2>/dev/null || echo "${3:-}")
  umount "$MNT" 2>/dev/null || diskutil unmount "$MNT" >/dev/null 2>&1 || true
  KILLED=0
  EXITED=1
  if is_kraken_pid "$PID"; then
    kill -INT "$PID" 2>/dev/null || true
    KILLED=1
    if ! wait_pid_exit "$PID"; then
      echo "warning: kraken-nfs (PID $PID) did not exit within 15 s; leaving $MNT.kraken-pid in place" >&2
      EXITED=0
    fi
  fi
  if [ "$KILLED" -eq 0 ]; then
    if [ -n "$PORT" ]; then
      PORT_PID=$(kraken_pid_on_port "$PORT" || true)
      if [ -n "$PORT_PID" ]; then
        kill -INT "$PORT_PID" 2>/dev/null || true
        KILLED=1
        if ! wait_pid_exit "$PORT_PID"; then
          echo "warning: kraken-nfs (PID $PORT_PID) did not exit within 15 s" >&2
          EXITED=0
        fi
      else
        pkill -INT -f "kraken-nfs .*--port $PORT( |$)" 2>/dev/null || true
      fi
    else
      echo "note: unknown server PID/port for $MNT (pass port as the 3rd argument); kraken-nfs left running" >&2
    fi
  fi
  if [ "$EXITED" -eq 1 ] && { [ "$KILLED" -eq 1 ] || [ -n "$PORT" ]; }; then
    rm -f "$MNT.kraken-pid" "$MNT.kraken-port"
  fi
  echo "unmounted $MNT"; exit 0
fi
[ "$1" = "--no-build" ] && { NO_BUILD=1; shift; }
STORE="${1:?store path required}"; MNT="$(trim_slash "${2:-$HOME/KrakenVol}")"; PORT="${3:-11111}"
[ -x "$BIN" ] || { [ -n "$NO_BUILD" ] && { echo "kraken-nfs is not built: run 'cd $DIR && cargo build --release'" >&2; exit 1; }; (cd "$DIR" && cargo build --release); }
mkdir -p "$MNT" "$HOME/Library/Logs"
SERVER_PID=""
STARTED_SERVER=0
cleanup_server() {
  if [ "$STARTED_SERVER" -eq 1 ] && is_kraken_pid "$SERVER_PID"; then
    kill -INT "$SERVER_PID" 2>/dev/null || true
    wait_pid_exit "$SERVER_PID" || true
  fi
}
EXISTING_PID=$(kraken_pid_on_port "$PORT" || true)
if [ -n "$EXISTING_PID" ]; then
  SERVER_PID="$EXISTING_PID"
elif nc -z 127.0.0.1 "$PORT" 2>/dev/null; then
  echo "port $PORT is already in use by a process other than kraken-nfs" >&2
  exit 1
else
  nohup "$BIN" "$STORE" --port "$PORT" --profile "${KRAKEN_PROFILE:-balanced}" --seal-after "${KRAKEN_SEAL_AFTER:-1}" > "$HOME/Library/Logs/kraken-nfs.log" 2>&1 &
  SERVER_PID=$!
  STARTED_SERVER=1
  i=0
  while [ "$i" -lt 40 ]; do
    sleep 0.25
    if is_kraken_pid "$SERVER_PID" && nc -z 127.0.0.1 "$PORT" 2>/dev/null; then
      break
    fi
    if ! kill -0 "$SERVER_PID" 2>/dev/null; then
      echo "kraken-nfs exited before listening on port $PORT (see $HOME/Library/Logs/kraken-nfs.log)" >&2
      exit 1
    fi
    i=$((i + 1))
  done
  if ! is_kraken_pid "$SERVER_PID" || ! nc -z 127.0.0.1 "$PORT" 2>/dev/null; then
    echo "kraken-nfs did not listen on port $PORT within 10 s" >&2
    cleanup_server
    exit 1
  fi
fi
# locallocks: flock/fcntl locks are handled by the kernel client (single-client loopback volume);
# soft: a wedged server fails calls instead of hanging processes forever; noatime: skip atime SETATTRs.
if ! mount_nfs -o vers=3,tcp,port="$PORT",mountport="$PORT",locallocks,soft,noatime,rsize=1048576,wsize=1048576,readahead=64,rdirplus 127.0.0.1:/ "$MNT"; then
  cleanup_server
  exit 1
fi
echo "$PORT" > "$MNT.kraken-port"
[ -n "$SERVER_PID" ] && echo "$SERVER_PID" > "$MNT.kraken-pid"
echo "mounted $STORE at $MNT (read-write). Unmount: $0 --umount $MNT"
