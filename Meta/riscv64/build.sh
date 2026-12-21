#!/bin/sh
# Cross-compile Ladybird for riscv64 Linux inside the container from ./Containerfile.
#
#   Meta/riscv64/build.sh                 # configure (builds the vcpkg dependencies) and build
#   Meta/riscv64/build.sh deps            # only build the vcpkg dependencies, continuing past failures
#   Meta/riscv64/build.sh shell           # interactive shell in the container
#   Meta/riscv64/build.sh <cmd...>        # run a command in the container
#
# Output: Build/riscv64/ (CMake build), vcpkg in Build/vcpkg, caches in Build/caches.
# ENABLE_JS_JIT=OFF Meta/riscv64/build.sh builds without the JavaScript JIT (on by default).
set -e
cd "$(dirname "$0")/../.."
IMAGE=${IMAGE:-ladybird-riscv64}
JOBS=${JOBS:-$(nproc)}

mkdir -p Build/caches Build/cargo-home

run() {
	exec podman run --rm $TTY -v "$PWD":/src:Z -w /src \
		-e VCPKG_ROOT=/src/Build/vcpkg \
		-e CARGO_HOME=/src/Build/cargo-home \
		-e LADYBIRD_SOURCE_DIR=/src -e LADYBIRD_MAIN_SOURCE_DIR=/src \
		-e VCPKG_MAX_CONCURRENCY="$JOBS" -e CMAKE_BUILD_PARALLEL_LEVEL="$JOBS" \
		-e VCPKG_BINARY_SOURCES="clear;files,/src/Build/caches/vcpkg-binary-cache,readwrite" \
		-e X_VCPKG_ASSET_SOURCES="clear;x-azurl,https://vcpkg-assets.ladybird.org/source-assets/,,read" \
		"$IMAGE" "$@"
}

TTY=
case "$1" in
shell) TTY=-it; run bash ;;
deps)
	# Same triplets, overlays and install root as the CMake configure step, so the results are reused there.
	# Needs Build/riscv64/build-vcpkg-variables.cmake, which the first CMake configure writes.
	mkdir -p Build/caches/vcpkg-binary-cache
	run sh -c "
		set -e
		test -x Build/vcpkg/vcpkg || Build/vcpkg/bootstrap-vcpkg.sh -disableMetrics
		Build/vcpkg/vcpkg install --no-print-usage --keep-going \
			--triplet=riscv64-linux-dynamic --host-triplet=x64-linux-dynamic \
			--overlay-triplets=Meta/CMake/vcpkg/release-triplets \
			--x-feature=qt --x-install-root=Build/riscv64/vcpkg_installed
	" ;;
"") ;;
*) run "$@" ;;
esac

run sh -c "
	set -e
	test -x Build/vcpkg/vcpkg || Build/vcpkg/bootstrap-vcpkg.sh -disableMetrics
	test -f Build/riscv64/build.ninja || cmake --preset Release -S . -B Build/riscv64 \
		-DVCPKG_CHAINLOAD_TOOLCHAIN_FILE=/src/Meta/riscv64/riscv64-linux-gnu.cmake \
		-DVCPKG_TARGET_TRIPLET=riscv64-linux-dynamic \
		-DVCPKG_HOST_TRIPLET=x64-linux-dynamic \
		-DLADYBIRD_BUILD_QT=ON
	cmake -DENABLE_JS_JIT=${ENABLE_JS_JIT:-ON} Build/riscv64 > /dev/null
	cmake --build Build/riscv64 -j $JOBS -- -k 0
"
