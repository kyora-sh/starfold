#!/usr/bin/env bash
set -euo pipefail
if [ -n "${STARFOLD_X264_LIB+set}" ]; then
	echo "::error::STARFOLD_X264_LIB is already set ('${STARFOLD_X264_LIB}'): the release selects its own x264"
	exit 1
fi
echo "STARFOLD_X264_LIB is unset"
