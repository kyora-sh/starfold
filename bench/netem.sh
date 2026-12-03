#!/usr/bin/env bash
# netem.sh <out.jsonl> [secs] [runs] [losses] : frame-arrival latency of the same loadgen
# content at the same pinned bitrate over the WebSocket, a raw TCP media connection and QUIC,
# through a link of 40 ms round trip (20 ms each way) that loses each packet with the given
# probability (percent) in each direction. The server (with Xvfb and loadgen) and the client
# run in network namespaces of their own; tunlink.py is the only path between them and does
# what tc netem would (DELAY_MS one way, 20 by default). Needs root, Xvfb, ./loadgen, a release
# build with x264 (STARFOLD_BIN) and PY, a Python with PyAV, websockets and aioquic.
# netem_table.py turns the output into a table.
#
# A loss may be "media/control" (tunlink.py): "3/0" loses only the packets of the media
# connections, "0/3" only those of the WebSocket. MEDIAS picks the transports (all three by
# default). With TRACE_DIR the server and each client write their bench traces there
# (trace_table.py); ARM labels the runs and, as "datagram" or "delivery", turns on the bench
# feedback of QUIC media (STARFOLD_BENCH_QUIC_FEEDBACK, QUIC_FEEDBACK); as "bbr", it sends QUIC
# with BBR (STARFOLD_BENCH_QUIC_CC) and the server's TCP with the kernel's bbr.
set -u
OUT=$1; SECS=${2:-60}; RUNS=${3:-3}; LOSSES=${4:-0 1 3}
MEDIAS=${MEDIAS:-ws tcp quic}; ARM=${ARM:-base}; TRACE_DIR=${TRACE_DIR:-}
[ -n "$TRACE_DIR" ] && mkdir -p "$TRACE_DIR"
case $ARM in datagram | delivery) FB=$ARM ;; *) FB= ;; esac
case $ARM in bbr) CC=bbr ;; *) CC= ;; esac
BIN=${STARFOLD_BIN:-../target/release/starfold}; PY=${PY:-python3}; KBPS=${KBPS:-8000}
cd "$(dirname "$(readlink -f "$0")")"
S="ip netns exec sfs"
C="ip netns exec sfc env -u http_proxy -u https_proxy -u all_proxy -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY"
ip netns del sfs 2>/dev/null; ip netns del sfc 2>/dev/null
ip netns add sfs; ip netns add sfc
LOSS=$(mktemp); echo 0 >"$LOSS"
python3 tunlink.py sfs 10.77.0.1 sfc 10.77.0.2 "${DELAY_MS:-20}" "$LOSS" >/tmp/netem-link.log 2>&1 &
link=$!
for i in $(seq 1 50); do grep -q up /tmp/netem-link.log && break; sleep 0.1; done

if [ -n "$CC" ]; then
	modprobe tcp_bbr 2>/dev/null
	$S sysctl -qw net.ipv4.tcp_congestion_control=bbr || echo "no tcp bbr"
fi
echo "server tcp cc: $($S sysctl -n net.ipv4.tcp_congestion_control)"
$S Xvfb :2 -screen 0 2560x1600x24 -nolisten tcp -ac -noreset >/dev/null 2>&1 &
sleep 2
DISPLAY=:2 STARFOLD_BENCH_TRACE=${TRACE_DIR:+$TRACE_DIR/server-$ARM.jsonl} STARFOLD_BENCH_QUIC_FEEDBACK=$FB \
	STARFOLD_BENCH_QUIC_CC=$CC \
	$S "$BIN" --addr=10.77.0.1 --port=6902 --framerate=60 --preset=ultrafast \
	--min-kbps="$KBPS" --max-kbps="$KBPS" --audio-enabled=false --enable-basic-auth=false \
	--listen-media-tcp=10.77.0.1:7002 --listen-quic=10.77.0.1:7003 >/tmp/netem-server.log 2>&1 &
for i in $(seq 1 50); do $S ss -ltn | grep -q ':6902 ' && break; sleep 0.2; done

: >"$OUT"
for loss in $LOSSES; do
	echo "$loss" >"$LOSS"; kill -HUP $link
	for run in $(seq 1 "$RUNS"); do
		for media in $MEDIAS; do
			DISPLAY=:2 $S ./loadgen 1920 1080 60 $((SECS + 12)) 300 150 >/dev/null 2>&1 &
			lg=$!
			sleep 2
			ct=${TRACE_DIR:+$TRACE_DIR/client-$ARM-${loss//\//_}-$run-$media.jsonl}
			t0=$(date +%s%3N)
			r=$(TRACE=$ct QUIC_FEEDBACK=$FB $C "$PY" nclient.py starfold 10.77.0.1:6902 "$SECS" 300 150 --media $media 2>>/tmp/netem-client.err | tail -1)
			t1=$(date +%s%3N)
			echo "{\"loss\":\"$loss\",\"arm\":\"$ARM\",\"run\":$run,\"t0\":$t0,\"t1\":$t1,\"trace\":\"$ct\",\"result\":${r:-null}}" >>"$OUT"
			echo "$ARM loss $loss run $run $media: $(echo "$r" | cut -c1-220)"
			kill $lg 2>/dev/null; wait $lg 2>/dev/null
			sleep 2
		done
	done
done
pkill -f "$BIN --addr=10.77.0.1"; pkill -f "Xvfb :2"; kill $link
ip netns del sfs; ip netns del sfc
