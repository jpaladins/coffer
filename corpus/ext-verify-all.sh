#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Everything ext-linux.py does, on copies inside Linux (much faster than on a
# Windows disk). Run as root from the root of the repository; results go to
# corpus/out/ext: reference volumes, and coffer/back/ for Coffer to read.
set -u
top=$(pwd)
out=$top/corpus/out/ext
w=$(mktemp -d)
mkdir -p "$w/v" "$out/img" "$out/coffer/back"
cp --sparse=always "$out"/coffer/*.img "$out"/coffer/*.img.json "$w/v/"
( python3 corpus/ext-linux.py make "$w/ref" && cp "$w"/ref/*.json "$out/" && cp "$w"/ref/img/* "$out/img/" ) &
for i in "$w"/v/*.img; do
    ( python3 corpus/ext-linux.py verify "$i" "$i.json" || echo "FAILED $i" ) &
done
wait
cp "$w"/v/*.img "$w"/v/*.linux.json "$out/coffer/back/"
rm -r "$w"
