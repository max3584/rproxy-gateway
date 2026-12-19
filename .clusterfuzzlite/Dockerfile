# ClusterFuzzLite（OSS-Fuzz の仕組み）で fuzz/ のターゲットをビルドするためのイメージ。CI のファジングは
# .github/workflows/fuzz.yml・fuzz-long.yml（cargo-fuzz を直接）で、これは使わない。OSS-Fuzz の道具で手元で
# 動かすとき（python infra/helper.py build_fuzzers --external …）と、OpenSSF Scorecard の Fuzzing の検出のため。
# FROM はタグと digest で固定する（Renovate が上げる）。
FROM gcr.io/oss-fuzz-base/base-builder-rust:latest@sha256:3ed8bf79986e2c6b008d871c387303c9f9a01d21f92a559dc5e4ce17ea5a2ef8
COPY . $SRC/rproxy-gateway
WORKDIR $SRC/rproxy-gateway
COPY .clusterfuzzlite/build.sh $SRC/
