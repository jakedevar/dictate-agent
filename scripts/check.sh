#!/usr/bin/env bash
# The project's own check under the name that rsi2 looks for: 0 when all is well.
set -euo pipefail
cd "$(dirname "$0")/.."
# rsi2 runs this in a room without a network, a user or a graphics card, so
# ort-sys cannot fetch ONNX Runtime, and Xvfb neither makes this folder for its
# sockets nor survives the driver of a card that is not there.
[ ! -d target/ort ] || export ORT_LIB_LOCATION="$PWD/target/ort"
if [ ! -e /tmp/.X11-unix ]; then
    export CARGO_PROFILE_DEV_DEBUG=0 # what is built there may lie in memory
    mkdir -m 1777 /tmp/.X11-unix
    export __EGL_VENDOR_LIBRARY_FILENAMES=/usr/share/glvnd/egl_vendor.d/50_mesa.json
fi
exec just check-cpu
