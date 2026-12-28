#!/bin/bash
# herdr startup hook: run blink.py once, in the background, so the hook returns.
dir="$(cd "$(dirname "$0")" && pwd)"
pidfile="$dir/blink.pid"
if [ -f "$pidfile" ] && kill -0 "$(cat "$pidfile")" 2>/dev/null; then exit 0; fi
nohup /usr/bin/python3 -I "$dir/blink.py" >>"$dir/blink.log" 2>&1 &
echo $! >"$pidfile"
