#!/usr/bin/env bash
# ファジング（fuzz/、cargo-fuzz）の CI の手順。.github/workflows/fuzz.yml と fuzz-long.yml が使う。
#
#   scripts/fuzz.sh build                全部のターゲットをビルドして（nightly、cargo-fuzz、AddressSanitizer、
#                                        debug assertions）fuzz-targets.tar.gz にまとめる。ターゲットの名前を
#                                        ステップの出力 `targets`（JSON の配列）に書く
#   scripts/fuzz.sh run TARGET SECONDS   TARGET を SECONDS 秒動かす。fuzz/corpus/TARGET と fuzz/seeds/TARGET から
#                                        始め、新しい入力は fuzz/corpus/TARGET に、落ちた入力は fuzz/artifacts/TARGET/ に
#   scripts/fuzz.sh merge TARGET         fuzz/corpus/TARGET を小さくする（libFuzzer の -merge=1）。キャッシュに入れる前に
#
# リポジトリの直下で動かす。run と merge は build のバイナリを fuzz-bin/（かその隣のアーカイブ）に置いておく。
set -euo pipefail

# ASan でビルドしている。LeakSanitizer は有効のまま
export ASAN_OPTIONS="${ASAN_OPTIONS:-detect_odr_violation=0}"

summary() {
	if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
		printf '%s\n' "$@" >>"$GITHUB_STEP_SUMMARY"
	fi
}

binary() {
	if [ ! -x "fuzz-bin/$1" ]; then
		mkdir -p fuzz-bin
		tar -xzf fuzz-targets.tar.gz -C fuzz-bin
	fi
	echo "fuzz-bin/$1"
}

case "${1:-}" in
build)
	# ターゲットを明示する（taiki-e/install-action の cargo-fuzz は musl のビルドで、そのままだと自分のターゲットを選ぶ）
	# fuzz/Cargo.lock のとおりに（cargo-fuzz には --locked がないので、先に --locked で解決できるかを確かめる）
	cargo +nightly metadata --locked --format-version 1 --manifest-path fuzz/Cargo.toml >/dev/null
	(cd fuzz && cargo +nightly fuzz build --release --debug-assertions --target x86_64-unknown-linux-gnu)
	targets=$(cd fuzz && cargo +nightly fuzz list)
	dir=fuzz/target/x86_64-unknown-linux-gnu/release
	# shellcheck disable=SC2086 # one name per word
	tar -czf fuzz-targets.tar.gz -C "$dir" $targets
	# shellcheck disable=SC2086
	json=$(printf '%s\n' $targets | python3 -c 'import json, sys; print(json.dumps(sys.stdin.read().split()))')
	echo "targets: $json"
	if [ -n "${GITHUB_OUTPUT:-}" ]; then
		echo "targets=$json" >>"$GITHUB_OUTPUT"
	fi
	;;
run)
	target=$2
	seconds=$3
	bin=$(binary "$target")
	mkdir -p "fuzz/corpus/$target" "fuzz/artifacts/$target"
	before=$(find "fuzz/corpus/$target" -type f | wc -l)
	status=0
	"$bin" "fuzz/corpus/$target" "fuzz/seeds/$target" \
		-max_total_time="$seconds" \
		-timeout=30 \
		-rss_limit_mb=4096 \
		-print_final_stats=1 \
		-artifact_prefix="fuzz/artifacts/$target/" 2>&1 | tee fuzz.log || status=$?
	after=$(find "fuzz/corpus/$target" -type f | wc -l)
	runs=$(sed -n 's/^stat::number_of_executed_units: *//p' fuzz.log | tail -n 1)
	crashes=$(find "fuzz/artifacts/$target" -type f | wc -l)
	if [ "$status" -eq 0 ]; then result=ok; else result="**failed** (exit $status)"; fi
	summary "| Target | Time | Runs | Corpus | Crashes | Result |" "|---|---:|---:|---:|---:|---|"
	summary "| \`$target\` | ${seconds} s | ${runs:-?} | $before → $after | $crashes | $result |"
	exit "$status"
	;;
merge)
	target=$2
	bin=$(binary "$target")
	mkdir -p "fuzz/corpus-merged/$target" "fuzz/corpus/$target"
	"$bin" -merge=1 -timeout=30 -rss_limit_mb=4096 \
		"fuzz/corpus-merged/$target" "fuzz/corpus/$target" "fuzz/seeds/$target"
	before=$(find "fuzz/corpus/$target" -type f | wc -l)
	rm -rf "fuzz/corpus/$target"
	mv "fuzz/corpus-merged/$target" "fuzz/corpus/$target"
	after=$(find "fuzz/corpus/$target" -type f | wc -l)
	echo "corpus of $target minimised: $before → $after inputs"
	;;
*)
	sed -n '2,11p' "$0"
	exit 2
	;;
esac
