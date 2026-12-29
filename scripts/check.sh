#!/usr/bin/env bash
# The project's own check under the name that rsi2 looks for: 0 when all is well.
set -euo pipefail
cd "$(dirname "$0")/.."
# rsi2 runs this without a network, where ort-sys cannot fetch ONNX Runtime.
[ ! -d target/ort ] || export ORT_LIB_LOCATION="$PWD/target/ort"
exec just check-cpu
