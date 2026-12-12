#!/usr/bin/env bash
# Screenshots of the web page for the docs (docs/user/web.md, README.md), in docs/images/.
#
# Starts vajradb-server on a temporary directory and a free port, loads a small made-up plant
# into it with vajradb-cli (six hours of readings generated here: noise, a step change, a short
# Bad stretch), then captures fixed-size PNGs with headless Chrome or Chromium. Run by hand,
# from anywhere in the repository: scripts/screenshots.sh. Needs the release binaries (built if
# missing) and google-chrome, chromium or chromium-browser; pngquant or ImageMagick, and optipng,
# shrink the PNGs if installed.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
bin=${CARGO_TARGET_DIR:-$root/target}/release
out=$root/docs/images
if [[ ! -x $bin/vajradb-server || ! -x $bin/vajradb-cli ]]; then
  cargo build --release --manifest-path "$root/Cargo.toml" -p vajradb-server -p vajradb-cli
fi
chrome=
for c in google-chrome chromium chromium-browser; do
  command -v "$c" >/dev/null && { chrome=$c; break; }
done
[[ -n $chrome ]] || { echo "screenshots.sh: no google-chrome, chromium or chromium-browser found" >&2; exit 1; }

tmp=$(mktemp -d)
server=
cleanup() {
  [[ -n $server ]] && kill "$server" 2>/dev/null && wait "$server" 2>/dev/null
  rm -rf "$tmp"
}
trap cleanup EXIT

# The server on a free port: it prints the address it bound.
"$bin/vajradb-server" --dir "$tmp/data" --listen 127.0.0.1:0 >"$tmp/server.out" 2>"$tmp/server.err" &
server=$!
for _ in $(seq 100); do
  grep -q '^listening on' "$tmp/server.out" 2>/dev/null && break
  sleep 0.1
done
addr=$(sed -n 's/^listening on //p' "$tmp/server.out" | head -n1)
[[ -n $addr ]] || { cat "$tmp/server.err" >&2; exit 1; }
url=http://$addr
cli() { "$bin/vajradb-cli" "$@" --server "$url" >/dev/null; }

# Six hours of readings every 30 s, in milliseconds, ending now.
end=$(( $(date +%s) / 10 * 10 * 1000 ))
start=$(( end - 6 * 3600 * 1000 ))
bad_from=$(( start + 4 * 3600 * 1000 ))
bad_to=$(( bad_from + 60 * 1000 ))
# series FILE SEED BASE NOISE AMPLITUDE [STEP_AT STEP]: a slow wave with noise, plus a step.
series() {
  awk -v s="$start" -v e="$end" -v seed="$2" -v base="$3" -v noise="$4" -v amp="$5" \
      -v at="${6:-0}" -v step="${7:-0}" -v bf="${8:-0}" -v bt="${9:-0}" 'BEGIN {
    srand(seed)
    for (t = s; t <= e; t += 30000) {
      h = (t - s) / 3600000
      v = base + amp * sin(h * 1.3 + seed) + noise * (rand() + rand() + rand() - 1.5)
      if (at && t >= at) v += step
      q = (t >= bf && t < bt) ? 2147483648 : 0
      printf "%d,%.3f,%d\n", t, v, q
    }
  }' >"$tmp/$1.csv"
}

# The plant: tag, codec, dev, then the series.
# TI-101's step, 0.125, is exact in binary, so its recorded values print as they are.
while read -r tag codec dev step args; do
  name=${tag//\//_}
  # shellcheck disable=SC2086
  series "$name" $args
  cli import --tag "$tag" --codec "$codec" --dev "$dev" --step "$step" "$tmp/$name.csv"
done <<EOF
plant/area1/boiler1/TI-101 swinging_door 0.125 0.125 1 482 0.6 3 $(( start + 3 * 3600 * 1000 )) 8 $bad_from $bad_to
plant/area1/boiler1/PI-102 swinging_door 0.05 0.01 2 41.5 0.05 0.8
plant/area1/boiler1/FI-103 swinging_door 0.2 0.05 3 118 0.4 6
plant/area1/boiler1/LI-104 swinging_door 0.2 0.05 4 52 0.3 3
plant/area1/boiler2/TI-201 swinging_door 0.2 0.05 5 476 0.3 2
plant/area1/boiler2/PI-202 swinging_door 0.05 0.01 6 40.8 0.05 0.6
plant/area1/pump1/FI-111 swinging_door 0.2 0.05 7 64 0.3 5
plant/area1/pump1/II-112 swinging_door 0.1 0.01 8 37 0.15 2
plant/area2/tank1/LI-301 swinging_door 0.2 0.05 9 71 0.3 12
plant/area2/tank1/TI-302 swinging_door 0.1 0.01 10 24 0.1 1.5
plant/area2/compressor1/PI-401 swinging_door 0.05 0.01 11 7.2 0.03 0.3
EOF
# The pump's running state: on, off for forty minutes, on again.
awk -v s="$start" -v e="$end" 'BEGIN {
  for (t = s; t <= e; t += 30000) {
    m = (t - s) / 60000
    printf "%d,%d\n", t, (m >= 150 && m < 190) ? 0 : 1
  }
}' >"$tmp/running.csv"
cli import --tag plant/area1/pump1/running --codec deadband --dev 0.1 --step 0.1 "$tmp/running.csv"

tab=$'\t'
cat >"$tmp/metadata.tsv" <<EOF
plant/area1/boiler1/TI-101${tab}Boiler 1 superheated steam temperature${tab}degC${tab}area=1${tab}equipment=boiler1${tab}kind=temperature
plant/area1/boiler1/PI-102${tab}Boiler 1 drum pressure${tab}bar${tab}area=1${tab}equipment=boiler1${tab}kind=pressure
plant/area1/boiler1/FI-103${tab}Boiler 1 feedwater flow${tab}m3/h${tab}area=1${tab}equipment=boiler1${tab}kind=flow
plant/area1/boiler1/LI-104${tab}Boiler 1 drum level${tab}%${tab}area=1${tab}equipment=boiler1${tab}kind=level
plant/area1/boiler2/TI-201${tab}Boiler 2 superheated steam temperature${tab}degC${tab}area=1${tab}equipment=boiler2${tab}kind=temperature
plant/area1/boiler2/PI-202${tab}Boiler 2 drum pressure${tab}bar${tab}area=1${tab}equipment=boiler2${tab}kind=pressure
plant/area1/pump1/FI-111${tab}Feed pump 1 discharge flow${tab}m3/h${tab}area=1${tab}equipment=pump1${tab}kind=flow
plant/area1/pump1/II-112${tab}Feed pump 1 motor current${tab}A${tab}area=1${tab}equipment=pump1${tab}kind=current
plant/area1/pump1/running${tab}Feed pump 1 running${tab}${tab}area=1${tab}equipment=pump1${tab}kind=state
plant/area2/tank1/LI-301${tab}Condensate tank level${tab}%${tab}area=2${tab}equipment=tank1${tab}kind=level
plant/area2/tank1/TI-302${tab}Condensate tank temperature${tab}degC${tab}area=2${tab}equipment=tank1${tab}kind=temperature
plant/area2/compressor1/PI-401${tab}Instrument air pressure${tab}bar${tab}area=2${tab}equipment=compressor1${tab}kind=pressure
EOF
cli metadata "$tmp/metadata.tsv"

# shot NAME HEIGHT HASH: the page at 1280 x HEIGHT, opened on the link HASH.
shot() {
  "$chrome" --headless=new --disable-gpu --no-first-run --no-default-browser-check \
    --user-data-dir="$tmp/chrome" --hide-scrollbars --force-prefers-reduced-motion \
    --blink-settings=preferredColorScheme=1 --virtual-time-budget=5000 \
    --window-size=1280,"$2" --screenshot="$out/$1.png" "$url/#$3" 2>/dev/null
  # Down to 256 colours (a third of the size or less), with whichever tool is installed.
  if command -v pngquant >/dev/null; then pngquant --force --ext .png 256 "$out/$1.png"
  elif command -v magick >/dev/null; then magick "$out/$1.png" -colors 256 "PNG8:$out/$1.png"
  fi
  if command -v optipng >/dev/null; then optipng -quiet -o2 "$out/$1.png"; fi
}
mkdir -p "$out"
tag=tag=plant%2Farea1%2Fboiler1%2FTI-101
shot web-trend 800 "$tag&from=$start&to=$end"
shot web-search 800 "search=pressure&tag=plant%2Farea1%2Fboiler1%2FPI-102&from=$start&to=$end"
shot web-recorded 1150 "$tag&from=$(( bad_from - 240000 ))&to=$(( bad_to + 240000 ))"
ls -l "$out"
