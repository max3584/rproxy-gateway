#!/bin/bash -eu
# ClusterFuzzLite のビルド（.clusterfuzzlite/Dockerfile）：fuzz/ の全部のターゲットと種の入力を $OUT に置く。
cd "$SRC/rproxy-gateway"
cargo fuzz build -O --debug-assertions
for target in $(cargo fuzz list); do
	cp "fuzz/target/x86_64-unknown-linux-gnu/release/$target" "$OUT/"
	if [ -d "fuzz/seeds/$target" ]; then
		(cd "fuzz/seeds/$target" && zip -q -r "$OUT/${target}_seed_corpus.zip" .)
	fi
done
