#!/bin/sh
# Bytes per point on the public datasets that Sim-Piece and Mix-Piece are evaluated on (the
# UCR archive series plus wind and pressure sensor data), as reported in docs/compression.md.
#
#   scripts/public-datasets.sh                 # all of them
#   scripts/public-datasets.sh Wafer Pressure  # some of them
#
# The files come from the Sim-Piece repository at a fixed commit and are cached in
# target/datasets. Each is `timestamp,value` per line.
set -eu
cd "$(dirname "$0")/.."
commit=8b20523c2f255424f09b45b6d5e9165664f86c45
url=https://raw.githubusercontent.com/xkitsios/Sim-Piece/$commit/src/test/resources
dir=target/datasets
[ $# -gt 0 ] || set -- Cricket FaceFour Lightning MoteStrain Wafer WindSpeed WindDirection Pressure

cargo build --quiet --release -p vajradb-cli
mkdir -p "$dir"
for name in "$@"; do
    if [ ! -f "$dir/$name.csv" ]; then
        curl -fsSL "$url/$name.csv.gz" | gunzip > "$dir/$name.csv.part"
        mv "$dir/$name.csv.part" "$dir/$name.csv"
    fi
    "${CARGO_TARGET_DIR:-target}/release/vajradb-cli" bench "$dir/$name.csv"
    echo
done
