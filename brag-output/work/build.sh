#!/bin/sh
# Rebuild both brag videos from source: the tmux recording in caps/, the two
# compositions, and the scripts. Needs node, python3, ffmpeg and Google Chrome.
set -eu
cd "$(dirname "$0")"
python3 -I scripts/ans2json.py caps frames.js

# name, composition, soundtrack, seconds, poster frame (a settled closing frame)
build() {
  name=$1 page=$2 song=$3 secs=$4 poster=$5
  python3 -I scripts/synth.py "$song" "$song.wav"
  rm -rf "frames-$name"
  node scripts/render.mjs "$page" "frames-$name" "$secs"
  cp "frames-$name/f$poster.jpg" "../$name/brag.jpg"
  cp "frames-$name/f$poster.jpg" "frames-$name/f00000.jpg"  # poster as frame 0 = thumbnail
  ffmpeg -loglevel error -y -framerate 30 -i "frames-$name/f%05d.jpg" -i "$song.wav" \
    -c:v libx264 -pix_fmt yuv420p -crf 18 -preset medium -c:a aac -b:a 192k -ac 2 \
    -shortest -movflags +faststart "../$name/brag.mp4"
}
build fight-night fight-night.html fight-night 21 00615
build progress-report progress.html progress 20 00585
