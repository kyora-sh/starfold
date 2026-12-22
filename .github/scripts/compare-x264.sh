#!/usr/bin/env bash
set -euo pipefail
shopt -s dotglob
patched=${1:?usage: compare-x264.sh <patched dir> <stock dir>}
stock=${2:?missing stock dir}
fail() {
	echo "::error::compare-x264.sh: $*"
	exit 1
}
if cmp -s "$patched/lib/libx264.a" "$stock/lib/libx264.a"; then
	fail "the patched and stock archives are identical"
elif [ "$?" != 1 ]; then
	fail "couldn't compare the x264 archives"
fi
expected=({1280x720,854x482}-{text,smallwin,scroll,video,corner,neighbour,reference,quantizer,reconfigure,key,nomap}-{t1crf,t1vbv,t1tight,t4crf}.h264 320x192-weighted.h264 176x48-{capped,subme,lookahead}.h264)
# the presets with deblocking need glibc's MALLOC_PERTURB_; see x264_streams.rs
if [ "$(uname)" = Linux ]; then
	expected+=(864x480-{text,smallwin,scroll,video,corner,fade,neighbour,reference,quantizer,reconfigure,key,nomap}-{veryfast,medium}.h264)
fi
for dir in "$patched" "$stock"; do
	want=$(realpath "$dir/lib/libx264.a")
	got=$(cat "$dir/streams.linked")
	[ "$got" = "$want" ] || fail "$dir linked $got instead of $want"
	streams=("$dir"/streams/*)
	[ "${#streams[@]}" = "${#expected[@]}" ] || fail "expected ${#expected[@]} streams in $dir"
	for name in "${expected[@]}"; do
		file=$dir/streams/$name
		[[ -f $file && -s $file ]] || fail "missing or empty stream: $file"
	done
done
diff -qr "$patched/streams" "$stock/streams" || fail "x264 streams differ"
echo "all ${#expected[@]} x264 streams match"
