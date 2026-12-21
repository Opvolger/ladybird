# Port Ladybird to RISC-V (riscv64 Linux)

> **For a new Claude session:** read this whole file first. It is the single source of truth for
> this port. Continue from the first unchecked item under **Plan**, and update this file (status,
> findings, commands that worked or failed) *while working*, so a session that dies loses nothing.
> This file is intentionally **not committed**.

## Goal

Build Ladybird for riscv64 Linux by **cross-compiling on the Fedora x86_64 laptop** (no native
builds on the board, no builds under QEMU emulation), then run it on a RISC-V board.

## Git

- Branch **`feature/risc-v-support`**, created 2026-12-07 from `upstream/master` `f83486e032c`
  (2026-12-07). Local `master` is a year old (`f34361950c`, 2025-10-23) and was not used.
- Remotes: `origin` = `git@github.com:Opvolger/ladybird.git` (fork), `upstream` =
  `https://github.com/LadybirdBrowser/ladybird.git` (added 2026-12-07).
- Old attempt: `origin/riscv64_linux_build` (2025-09, native build on an OrangePi RV2 / Ubuntu).
  Its triplets, `host_platform` change, angle/libvpx overlay changes etc. are **already upstream**
  (`b28a97b3998 Meta: Add build support for RISC-V (riscv64)`, 2025-10-22, and follow-ups).

## Machines

- **Laptop (build host):** Fedora 45 x86_64, 16 threads, 30 GB RAM, podman 6.2.1.
  **Disk: only ~52 GB free** (95% full); vcpkg + Qt + Ladybird cross build may need a lot of that.
  No cmake/ninja/clang on the host; Claude has no sudo (ask the user for `sudo dnf install ...`).
  Fedora's `gcc-riscv64-linux-gnu` has an **empty sysroot** (kernel-only), so it is not usable.
  `qemu-riscv64` (user mode) is installed: handy to run single test binaries, not for building.
- **Boards** (access details: `~/code/source-engine/port-to-riscv.md`,
  `~/code/linux-drm-jh7110/README.md`):
  - Milk-V Jupiter (SpacemiT K1, RVV 1.0, AMD R9 290 over PCIe), `ssh 192.168.2.32`, Debian 13,
    glibc 2.41. Power: `~/code/linux-kernel-jupiter-1/milkv-tools/power.sh`.
  - StarFive VisionFive 2 (JH7110, PowerVR via Zink), `ssh 192.168.2.23`, Debian 13.
- Reuse from source-engine: Debian trixie podman container with `crossbuild-essential-riscv64`
  (`~/code/source-engine/scripts/riscv64/Containerfile`); docker.io pull workaround:
  `echo '{}' > /tmp/empty-auth.json; REGISTRY_AUTH_FILE=/tmp/empty-auth.json podman build ...`.

## State of upstream (2026-12-07) regarding riscv64

What is already there:
- `AK/Platform.h` `ARCH(RISCV64)`; `AK/StackUnwinder.h`, `LibCore/CrashHandlerPOSIX.cpp` (riscv
  crash stacks, 2026-10), `LibSandbox/Seccomp.cpp` (`AUDIT_ARCH_RISCV64`), UserAgent.
- vcpkg triplets `riscv64-linux[-dynamic]` (base/debug/release/sanitizer/distribution),
  angle + libvpx overlay ports know riscv64, `Meta/Utils/host_platform.py`, `vcpkg_deps.py`,
  `ladybird.py` sets `VCPKG_FORCE_SYSTEM_BINARIES` on riscv64 hosts.
- `compile_options.cmake`: no `-march=native` on riscv64.
- **JIT is optional**: `ENABLE_JS_JIT` defaults to OFF for non-x86_64/aarch64
  (`Meta/CMake/cmake_options.cmake`); LibJS then runs in its interpreter only. The assembly /
  codegen (LibJS `JIT/Rust/src/asm/{x86_64,aarch64}`, `Flap/src/target/{x86_64,aarch64}`,
  LibWasm `JIT/src/codegen/{x86_64,aarch64}`) is Rust, behind `cfg(target_arch)` / the `jit`
  feature. **To check:** does LibWasm's JIT and Flap's interpreter-assembly also fall back cleanly
  on riscv64 (not obviously gated in CMake)?

Build requirements (upstream docs): Qt **6.10+**, CMake 3.30+, GCC ≥ 14 or Clang ≥ 19
(CI: gcc-16 / clang-22), Rust 1.98.0 (`rust-toolchain.toml`), nasm, vcpkg (bootstrapped by
`Meta/ladybird.py`).

Cross-compile friendliness:
- All code generators are **Python** scripts now (IDL, IPC, embed-as-string, ...): no host-built
  C++ tools needed.
- Rust: `RUST_TARGET_TRIPLE` is a CMake cache variable (`Meta/CMake/rust_crate.cmake`), defaults to
  the host triple → set `-DRUST_TARGET_TRIPLE=riscv64gc-unknown-linux-gnu` and add that rustup target.
- vcpkg: set `VCPKG_TARGET_TRIPLET=riscv64-linux-dynamic` + `VCPKG_HOST_TRIPLET=x64-linux-dynamic`
  plus a chainloaded cross toolchain file.
- **Qt problem:** Debian 13 has Qt 6.8 (< 6.10). Options: build Qt via vcpkg
  (`LADYBIRD_BUILD_QT=ON`, needs host Qt tools too → long build), or a newer Debian (forky/sid) for
  Qt but then glibc newer than the boards' 2.41.

## BIG FINDING (2026-12-07): the JS and Wasm interpreters are Flap-generated assembly

- LibJS's bytecode interpreter is written in **Flap** (`Libraries/LibJS/Interpreter/interpreter.flap`,
  ~4.9k lines), a DSL that `Libraries/LibJS/Flap` (flapc, ~53k lines Rust) compiles to **x86_64 or
  aarch64 assembly** at build time (`Libraries/LibJS/Rust/build.rs`). Other architectures:
  `panic!("the interpreter does not support {other}")`. There is **no portable C++/Rust interpreter
  any more** (the 2025 riscv branch still had the C++ interpreter). So without a riscv64 Flap backend
  there is no JavaScript at all.
- LibWasm's interpreter is also Flap (`Libraries/LibWasm/Interpreter/interpreter.flap`, ~9k lines);
  its `build.rs` *does* fall back: without `cfg(wasm_interpreter)` every Wasm call traps
  (`TRAP_RUNTIME`). But crate `libwasm_jit` (unconditional dependency of `libwasm_engine`) does not
  compile on riscv64 (`codegen::target`, `convention::GPR_ARGUMENTS` etc. exist only for x86_64/aarch64).
- Flap backends: `src/target/aarch64.rs` (1758) + `aarch64/finalize.rs` (2859) + `aarch64/wasm.rs` (882);
  x86_64 similar. A riscv64 backend (modelled on aarch64: load/store, 3-operand) is the way to make
  Ladybird run on riscv64. `flapc::Architecture` enum in `src/lib.rs`.

## Plan

1. [x] Branch `feature/risc-v-support` from current upstream master.
2. [x] Decisions (user, 2026-12-07): target board **VisionFive 2** (192.168.2.23); **Qt via vcpkg**
       (`LADYBIRD_BUILD_QT=ON`); go ahead despite ~52 GB free (stop and report when it gets tight).
3. [x] Container `Meta/riscv64/Containerfile` (image `ladybird-riscv64`, built OK 2026-12-07):
       Debian trixie, host gcc 14 + crossbuild-essential-riscv64 (gcc 14), cmake 3.31, ninja, nasm,
       rustup 1.98.0 + `riscv64gc-unknown-linux-gnu`, riscv64 dev packages (GL/EGL/GBM/DRM, Vulkan,
       VA-API, X11/xcb, Wayland, xkbcommon, Pulse, PipeWire).
4. [x] CMake cross toolchain file + vcpkg chainload; get vcpkg deps building for riscv64.
       Running: `Meta/riscv64/build.sh` (log: `Build/riscv64-build.log`).
5. [ ] Configure + build Ladybird (`ENABLE_JS_JIT=OFF`), fix compile errors.
6. [ ] Test single binaries with `qemu-riscv64` (e.g. `js`, test-js) on the laptop.
7. [ ] Deploy to the board, run `Ladybird` / `headless-browser`.
8. [ ] Turn the fixes into clean commits (upstreamable).

## How to build

```bash
echo '{}' > /tmp/empty-auth.json   # anonymous docker.io pull (stale registry login on this laptop)
REGISTRY_AUTH_FILE=/tmp/empty-auth.json podman build -t ladybird-riscv64 -f Meta/riscv64/Containerfile Meta/riscv64
Meta/riscv64/build.sh > Build/riscv64-build.log 2>&1   # configure (vcpkg deps) + build -> Build/riscv64/
Meta/riscv64/build.sh shell                            # shell in the container
```

How it works:
- `Meta/ladybird.py` is **not** used: it uses one triplet as both target and host triplet. Instead
  `build.sh` runs `cmake --preset Release` with `VCPKG_TARGET_TRIPLET=riscv64-linux-dynamic`,
  `VCPKG_HOST_TRIPLET=x64-linux-dynamic`, `VCPKG_CHAINLOAD_TOOLCHAIN_FILE=Meta/riscv64/riscv64-linux-gnu.cmake`
  (compilers, `RUST_TARGET_TRIPLE=riscv64gc-unknown-linux-gnu`, pkg-config multiarch dir),
  `LADYBIRD_BUILD_QT=ON`, `ENABLE_JS_JIT=OFF`. vcpkg installs the manifest at configure time.
- vcpkg (`Build/vcpkg`, baseline `944dee8`) `scripts/toolchains/linux.cmake` already picks
  `riscv64-linux-gnu-g++` when target arch != host arch.
- Code change: `Meta/CMake/vcpkg/generate_vcpkg_toolchain_variables.cmake` wrote `set(ENV{CC} ...)`
  for every triplet, so the x64 host triplet would also use the riscv64 compiler. Now, when target and
  host triplet differ, it is wrapped in `if (TARGET_TRIPLET STREQUAL "<target triplet>")`.

## Progress log

- 2026-12-07: investigation (see above), branch created, container image built, first build started.
- 2026-12-07: build 1 failed in vcpkg at `libedit:riscv64-linux-dynamic` (configure: "libncurses,
  libcurses, libtermcap or libtinfo is required") → added `libncurses-dev:riscv64` to the
  Containerfile, rebuilt the image, restarted (finished ports come from `Build/caches/vcpkg-binary-cache`).
  Note: vcpkg stops at the first failing port; a failed configure leaves a stale `Build/riscv64/CMakeCache.txt`
  (then "unable to find Ninja"), remove `Build/riscv64/CMakeCache.txt Build/riscv64/CMakeFiles` before retrying.
- User priority (2026-12-07): first get it running on the board; JIT on/off benchmark on x86_64 later.
- 2026-12-07: build 2 failed at `libpsl:riscv64-linux-dynamic`: its `meson.build` calls
  `meson.get_compiler('c', native : true)`, vcpkg's native file (`none.txt`) has no compiler in cross
  builds → overlay port `libpsl/portfile.cmake` now writes a native file with `c = ['cc']` when
  `VCPKG_CROSSCOMPILING` (upstreamable).
- 2026-12-07: added `Meta/riscv64/build.sh deps`: `vcpkg install --keep-going` with the same triplets /
  overlays / install root as CMake, so one run shows all failing ports (log `Build/riscv64-deps.log`).
- 2026-12-07 deps run 1: everything built (skia, angle, ffmpeg, icu, harfbuzz, ...) except
  `libpsl:riscv64` (meson: `Unknown linker false`, because vcpkg's `none.txt` also sets `ar = false`
  → native file now sets `c`, `cpp`, `ar`) and `libxcrypt:x64` (host, "System package libltdl-dev is
  missing" → added `libltdl-dev` to the Containerfile); Qt was skipped because of those
  (libxcrypt → libsystemd → dbus → qtbase). Deps run 2 started.
- User allowed board control (2026-12-07): reboot and install packages on the VisionFive 2 as needed.
  Board: kernel `7.4.0-rc1-jh7110`, Debian 13.7, glibc 2.41, 7.7 GB RAM, 11 GB free on `/`.
- 2026-12-07 deps run 2: libpsl + libxcrypt OK; `qtbase:x64-linux-dynamic` (host Qt for moc/rcc) failed:
  it is built with qtbase's default Linux features (xcb, egl, opengl, xkbcommon, sm, xinput) and found
  no x64 X11/GL dev packages → Containerfile now installs the X11/GL dev list (`XGL_PKGS`) for amd64
  *and* riscv64, plus `libsm-dev libice-dev libxcb-xinput-dev`.
- Because x64 `.pc` files are now present: `base-triplets/riscv64-linux.cmake` sets
  `PKG_CONFIG_LIBDIR=/usr/lib/riscv64-linux-gnu/pkgconfig:/usr/share/pkgconfig` when the host is not
  riscv64 and that dir exists (vcpkg builds the riscv64 ports with its own `linux.cmake`, not with
  our toolchain file, so the toolchain's PKG_CONFIG_LIBDIR does not reach them). Changes the triplet
  ABI hash → all riscv64 ports rebuild once. Deps run 3 started.
  (Correction: vcpkg did *not* rebuild them; the base triplet is only `include()`d by
  `release-triplets/riscv64-linux-dynamic.cmake`, and vcpkg hashes only the triplet file itself. The
  earlier riscv64 ports were built before any x64 X11 dev packages existed, so they are fine.)
- 2026-12-07 deps run 3: `qtbase:x64` only failed on feature `opengl`: `OPENGL_opengl_LIBRARY-NOTFOUND`
  (`libOpenGL.so`, GLVND) → added `libopengl-dev libglx-dev` to `XGL_PKGS`. Deps run 4 started.
- 2026-12-07 deps run 4: **all vcpkg dependencies built** (Qt 6.11.3 for x64 host and riscv64, skia,
  ICU 78, ...). Plan item 4 done. Started CMake configure + Ladybird build (`Build/riscv64-build.log`).
- 2026-12-07 build run 1: configure OK (3547 steps). Harmless linker warning `-z pack-relative-relocs
  ignored` (bfd on riscv64; cleanup candidate). Failed in `LibWebView/AuthenticatorManager.cpp`:
  GCC 14 `-Werror=dangling-pointer` false positive in `AK::Vector<T&>::at()` → `compile_options.cmake`:
  `-Wno-dangling-pointer` for GCC < 15 (upstream CI uses gcc-16; GCC 14 is the documented minimum).
  `build.sh` now runs ninja with `-k 0` to see all failures in one run. Build run 2 started.
- Board: installed `fonts-liberation2` (Ladybird's default font). All other runtime libs (xcb, EGL,
  GL, Vulkan, Pulse, PipeWire, VA-API, Wayland) are already there. Accelerated Mesa:
  `. /opt/mesa-jh7110/env.sh`.
- 2026-12-07 build run 2 (`-k 0`, stopped at 1607/3401): **all C++ compiled**; the only failures are
  the Rust crates: `libjs_rust` (Flap: no riscv64 backend → build.rs panics), `libwasm_jit` (no
  riscv64 convention/codegen), and `TestRustCrashReport_*` (fixture built for the host: its rustc call
  in `Tests/LibWebView/CMakeLists.txt` lacked `--target=${RUST_TARGET_TRIPLE}` → fixed).
- `libwasm_jit` now compiles on targets without a code generator: `codegen/none.rs` (`generate` →
  `Err(CodeGeneration)`), `stubs_none.rs` (`ADAPTER_RESUME`), convention + regalloc constraints reuse
  AArch64's register model (`cfg(not(target_arch = "x86_64"))`), vector temps only on aarch64,
  crate-level `allow(dead_code)` there. `cargo check` with `-Dwarnings` clean for riscv64, x86_64,
  aarch64. (Wasm on riscv64 then traps at every call until Flap has a riscv64 backend.)
- Quick checks: `Meta/riscv64/build.sh sh -c 'RUSTFLAGS=-Dwarnings cargo check -q -p <crate> --target riscv64gc-unknown-linux-gnu'`.

### 2026-12-07 — riscv64 Flap backend (first version)
- Added `Architecture::Riscv64` to flapc (`Libraries/LibJS/Flap`):
  - `target/registers.rs`: `riscv64` register module + `RISCV64_REGS`. Pinned: s1 dispatch, s2 pc, s3 pb,
    s4 values, s5 exec_ctx, s6 heap base, s7 ip, s8 VM*, s9 INT32_TAG, s10 BOOLEAN_TAG,
    s11 INT32_TAG<<48, s0 frame base, fs0 canonical NaN. Temporaries a0-a7, t0-t4; scratch t5/t6/ft11;
    `ra` = assembler temporary (never live in handlers).
  - `target/description.rs`: riscv64 reuses the AArch64 ArchSpec with registers mapped
    (x0→a0, x1→a1, x9→t5, x10→t6, d16→ft11), cached as leaked statics.
  - `target/riscv64.rs`: opcodes (mostly `Asm(template)`), entry/exit/fallback, printer.
  - `target/riscv64/finalize.rs`: `impl Backend for Riscv64Backend`, a port of aarch64/finalize.rs.
    No flags: every compare is fused into a branch. 32-bit results are zero-extended (as on AArch64).
  - Wasm-only operations (numeric/vector/atomic/secondary dispatch) return an error: JS profile only.
- GNU as relaxes out-of-range conditional branches itself (beq → bne+j); `j` reaches ±1 MiB.
- `Libraries/LibJS/Rust/build.rs`: maps `riscv64` → `flapc::Architecture::Riscv64`.

### 2026-12-07 — first JS on the VisionFive 2 🎉
- Whole cross build succeeds (except the Rust unit-test step, see below); `libjs_rust` builds with
  the riscv64 Flap interpreter (generated `interpreter.S`: ~27k lines, 79 KB text).
- Board deploy: `rsync` of `Build/riscv64/{bin,lib,libexec,share}` + `vcpkg_installed/riscv64-linux-dynamic/{lib,share}`
  to `~/ladybird/Build/riscv64/` on the board, plus `sudo ln -s /home/opvolger/ladybird /src`
  (the binaries' RUNPATH is `/src/Build/riscv64/...`).
- First run failed: GC primitive-storage cage reserves 4 TiB (+32 GiB guard), but JH7110 (U74) is Sv39 →
  256 GiB user address space. Fix: on `ARCH(RISCV64)` cage = 16 GiB, guard = 1 GiB
  (`Libraries/LibGC/PrimitiveStorage.h`; guard only had to be 32 GiB for JIT accesses) and the matching mask in
  `Libraries/LibJS/Rust/build.rs` (the runtime cross-checks C++ vs Rust layout).
- `bin/js`: `console.log(1+2, "hallo", [1,2,3].map(x=>x*x), 0.1+0.2, Math.floor(-2.5), 2**31|0)` →
  `3 "hallo" Array [1, 4, 9] 0.30000000000000004 -3 -2147483648` ✔
- **LibJS runtime tests on the board: 8506 passed, 3 expected failures, 2236/2237 suites**
  (`bin/test-js-runtime /src/Tests/LibJS/Runtime /src/Tests/LibJS/Runtime/test-common.js`, 8 min).
  Only failure: `gc-moving-cells.js` uses the `jit` testing API (JIT is off) — not an interpreter bug.
- Other fixes in this round:
  - Image: rustup toolchain now with `--component rustfmt,clippy` (rust-toolchain.toml asks for them; otherwise
    rustup tries to install them at build time and fails with a `bin/cargo-clippy` conflict).
  - `Libraries/LibWeb/HTML/LocalNavigable.cpp:1598`: GCC rejects `cond ? NonnullRefPtr : nullptr` → wrapped in `RefPtr<...>{}`.
  - `Tests/CMakeLists.txt`: exclude `libjs_jit` from the Rust workspace tests when `ENABLE_JS_JIT=OFF`
    (still fails: something else still pulls in libjs_jit, and libgfx_rust tests miss libfreetype at link — TODO, not
    needed to run Ladybird).

### 2026-12-07 — Ladybird browser runs on the VisionFive 2 🎉🎉
- Also needed on the board: `vcpkg_installed/riscv64-linux-dynamic/Qt6` (Qt plugins) and
  `QT_PLUGIN_PATH=/src/Build/riscv64/vcpkg_installed/riscv64-linux-dynamic/Qt6/plugins`.
- GUI: started in the Plasma Wayland session (`XDG_RUNTIME_DIR=/run/user/1000 WAYLAND_DISPLAY=wayland-0`,
  `. /opt/mesa-jh7110/env.sh`): ladybird + hub/net/gpu/render processes all start. (spectacle cannot take a
  screenshot over ssh: KWin denies it.)
- Headless: `bin/ladybird --temporary-profile --headless=screenshot --screenshot-delay 20 --screenshot-path x.png URL`
  - data: page with HTML/CSS/JS/canvas renders correctly.
  - https://ladybird.org/ renders completely (network, TLS, images, web fonts) at 1024 px wide.
- TODO / known issues:
  - User agent says "Linux x86_64" (hardcoded somewhere).
  - Rust unit-test step (`Tests/rust-tests.stamp`) fails (libjs_jit pulled in; libgfx_rust tests miss libfreetype).
  - Wasm interpreter is not built for riscv64 (needs numeric/vector/atomic ops in the Flap backend).
  - Performance not measured yet; zext/sext sequences could use Zba/Zbb (U74 has them) behind a flag.
