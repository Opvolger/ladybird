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
  (2026-12-07). Local `master` was a year old (`f34361950c`, 2025-10-23) and was not used; on 2026-12-08 it and
  `origin/master` were fast-forwarded to `upstream/master` (`a30de80282f`).
- **`feature/risc-v-support-rebased`** (2026-12-22): the same commits rebased onto `upstream/master` `1ea9a5736a9`
  (2026-12-21), see the progress log. `feature/risc-v-support` was left as it was (`b14aa39ceaa`) until the user
  decides to replace it (needs a force push).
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
9. [x] **JS JIT for riscv64** (user request 2026-12-09; expected to be much faster). See the section
       "2026-12-09 — JS JIT for riscv64: plan" below for the steps.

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
  - ~~User agent says "Linux x86_64"~~ — intentional, see 2026-12-08.
  - ~~Rust unit-test step fails~~ — fixed 2026-12-08.
  - ~~Wasm interpreter is not built for riscv64~~ — done 2026-12-08.
  - Performance not measured yet; zext/sext sequences could use Zba/Zbb (U74 has them) behind a flag.

### 2026-12-08 — committed; user agent; WebAssembly interpreter for riscv64
- Committed everything so far on `feature/risc-v-support` (2dc0eb87334).
- User agent: **not a bug**. `Libraries/LibWebCommon/Loader/UserAgent.h` deliberately freezes the UA platform
  token to `X11; Linux x86_64` on every Linux (servers sniff it, as Chrome does on ARM). `navigator.platform` already
  reports `Linux riscv64` via `ARCH(RISCV64)`. Nothing to change.
- Without the Flap Wasm interpreter every Wasm call traps (`TRAP_RUNTIME`), so Wasm needs the riscv64 Flap backend
  for the `WebAssembly` profile (`Libraries/LibWasm/Interpreter/interpreter.flap`, ~9000 lines):
  - `Libraries/LibJS/Flap/src/target/riscv64/wasm.rs` (new): numeric ops (div/rem via M ext; clz/ctz/popcnt in
    software since rv64gc has no Zbb; trunc/nearest/ceil/floor via fcvt with rounding modes + |x| < 2^52 check),
    atomics (A ext: amoswap/amoadd .aqrl, lr/sc for cmpxchg, masked lr.w/sc.w loops for 8/16-bit), secondary
    dispatch tables (0xfb..0xff), ordered float branches.
  - **v128 without a V extension**: the allocator keeps v128 values in FPRs (shared with f64, as on AArch64). On
    riscv64 each allocatable FPR (fa0..fa3) has a 16-byte *shadow slot* in a "vector file" inside the Wasm entry frame
    (128 bytes: 4 register slots + 4 scratch slots), pointed at by s6 (unused by the Wasm profile). Vector ops,
    v128 loads/stores/spills (`MemoryWidth::Vector`) and vector moves (new `MoveVector` opcode, picked at selection
    when an operand is a Vector-class vreg) work on those slots lane by lane with t5/t6/ra and ft8..ft11, reproducing
    the SSE semantics the ops are specified by (pshufb, packsswb, minps NaN rules, cvttps2dq's 0x80000000, ...).
    Slow but correct; nested entries get their own vector file.
  - `riscv64.rs`: Wasm entry `wasm_interpreter(ip, argument)` / exit (240-byte frame, spill area like AArch64).
  - `Libraries/LibWasm/Engine/build.rs`: map `riscv64` (ELF) to the Flap backend; no `wasm_suspendable_calls` on
    riscv64 (AK's secondary stacks have no riscv64 port yet — only JSPI-style suspension needs them).
  - `Libraries/LibWasm/Engine/src/runtime/interpreter.rs`: memory-fault handler reads/writes the pc from
    `uc_mcontext.__gregs[0]` on riscv64 Linux.
  - Flap unit tests: added the riscv64 arms to test-only `match architecture` (all 363+ tests pass on the host;
    note: run them in debug, two `should_panic` tests rely on debug assertions).
- Dev loop without a full build: build `flapc` natively, generate the Wasm layout with a tiny host program that
  `#[path]`-includes `Libraries/LibWasm/Module/src/abi.rs` and prints `layout_constants()`, then
  `flapc --arch riscv64 --object-format elf --profile wasm --enable-assertions --input .../interpreter.flap
  --constants layout.conf --output wasm.S`, and assemble with `riscv64-linux-gnu-gcc -c` in the container.
- More fixes needed to get Wasm running:
  - `Libraries/LibWasm/JIT/src/stubs_none.rs`: the engine's `native` module (built whenever the interpreter is) needs
    `NativeCall`, `trap_exit`, `entry_trampoline`, `runtime_adapter`; added as no-code stand-ins (the JIT is off on
    riscv64, so the stubs are never made). `Stubs::trap_exit` gets `allow(dead_code)` off x86-64/AArch64.
  - **GC primitive-storage cage 16 GiB → 128 GiB on riscv64** (`PrimitiveStorage.h` + mask in `LibJS/Rust/build.rs`):
    with LibGC, Wasm memories are reserved *inside* the cage, and every memory32 reserves 8 GiB (4 GiB + 4 GiB
    offset guard). 16 GiB = only one memory → "cannot allocate memory". 128 GiB cage + 1 GiB guard + 32 GiB GC heap
    region = 161 GiB of the 256 GiB Sv39 user space; browser and all tests still start fine.
  - Bug found by the spec tests and fixed: i64.ctz used t6 both as result and as scratch.
- **Results on the VisionFive 2**:
  - `bin/test-wasm /src/Libraries/LibWasm/Tests` (needs `LADYBIRD_SOURCE_DIR=/src`): **48 passed, 0 failed**
    (38 skipped = spec parse tests whose fixtures are not generated).
  - **WebAssembly spec testsuite** (generated on the laptop: `cargo install wasm-tools`, testsuite tarball of the commit
    pinned in `Meta/CMake/wasm_spec_tests.cmake`, then `Meta/Generators/generate_libwasm_spec_test.sh` per `.wast` with
    `SKIP_PRETTIER=true`; copied to `~/wasm-spec` on the board): **58020 passed, 129 failed** — *all* 129 failures are
    "cannot allocate memory" in 10 files (align, align64, data, exports, exports0, memory_copy, memory_init,
    memory_init64, simd_align, simd_load) that keep many 8 GiB memories alive at once. No wrong results: every
    SIMD (simd_*), atomic, float and integer test that runs passes, so the v128 emulation is correct.
  - Headless Ladybird with a page that instantiates a Wasm module: `add(40, 2) = 42`, `navigator.platform` =
    `Linux riscv64`, `WebAssembly.validate(<simd module>)` = true.
  - LibJS runtime tests unchanged (8506 passed, 3 expected failures, only `gc-moving-cells.js` = JIT API).
- **Rust unit tests (`Tests/rust-tests.stamp`) build again** — the whole riscv64 build now succeeds (EXIT 0):
  - `Tests/CMakeLists.txt`: without the JS JIT, the workspace tests run with `--no-default-features` (the only default
    feature in the workspace is `jit`, which pulled libjs_jit in through libjs_rust, LibWeb bindings, the wasm
    utility and the test crates); `--package libwasm_jit` only for x86_64/aarch64 targets (its tests and examples
    run generated code); when cross-compiling, the test binaries link with
    `-Wl,-rpath-link,<vcpkg>/lib` (a cross `ld` does not find libharfbuzz.so's DT_NEEDED libfreetype otherwise).
  - `Libraries/LibJS/Rust/src/bytecode/mod.rs`: `native_disassembler` is only used by `dump` (not in tests) and by
    its own x86-64 tests → left out of test builds on other architectures (dead-code error with `-Dwarnings`).
  - `Libraries/LibWasm/Engine/src/runtime/jit.rs`: the test `code_goes_away_with_its_module` JIT-compiles a function
    → only on x86_64/aarch64.
  - Ran on the board: ak (71+71), libjs_rust (55), libwasm_engine (9), flapc (363), wasm_profile (30), assertions,
    closures, operand_arrays, profiling: all pass. `interpreter_assembly` only fails because its snapshot files
    (sources) are not on the board.
- Remaining TODO / ideas:
  - The 10 spec files above: memories of a test harness are not collected in time; on x86-64 the 4 TiB cage hides
    this. Could make memory32 guard regions smaller on riscv64 with explicit bounds checks — not worth it now.
  - `wasm_suspendable_calls` (JSPI): port `AK/Rust/src/secondary_stack.rs` to riscv64.
  - Performance: v128 emulation is memory-based and slow; Zba/Zbb (U74 has them) for clz/ctz/cpop/zext.
  - Before PRs: split into commits per library (Meta, LibGC, Flap backend, Flap Wasm, LibWasm, Tests), drop this file.

### 2026-12-08 — run/deploy scripts
- `deploy-to-board.sh [host]` (repo root, not for upstream): rsyncs `Build/riscv64/{bin,lib,libexec,share}` and
  `vcpkg_installed/riscv64-linux-dynamic/{lib,share,Qt6}` to `~/ladybird/Build/riscv64/` on the board.
- `~/run-ladybird.sh` on the board: sets `QT_PLUGIN_PATH`, Wayland session vars (when run over ssh) and the
  JH7110 Mesa env, then starts `bin/ladybird [URL]`; `--screenshot OUT.png URL` = headless screenshot (tested OK).

### 2026-12-08 — "Pages are painted on the CPU" (GPU painting off)
- Not a Vulkan driver problem: the PowerVR driver (`/opt/mesa-jh7110`) has every extension Ladybird needs, and
  `libexec/ladybird-probe` reports the GPU correctly in 0.2 s.
- Cause: the hub starts `ladybird-probe` and a 4 s timer; strace showed the probe exiting after 0.4 s, but the hub's
  event loop was busy for ~12 s (starting up on the slow U74), so the timer ran first → "The system probe failed: It
  did not report in time" → feature `gpu_painting` = Unsupported (`--force-enable-features` does not override that,
  and the failure also deletes the cached `SystemFacts.json`, so every launch fails again).
- Fix (`Libraries/LibWebView/SystemProbeClient.cpp`, upstreamable, portable — no `poll()`, the file is also built on
  Windows): a timer that fires more than 2× the timeout after it started gives the probe one more timeout. Tested on
  the board: no probe failure any more.
- TODO: why is the hub's event loop blocked ~11–12 s at startup (between spawning the first render process and the
  second one)?
- Second (real) cause, found after the timer fix: `SystemFacts.json` had no `gpu`. `Process::helper_process_environment`
  passes the GPU processes (Compositor, probe, video decoder) only `VK_*`, `MESA_*`, `RADV_*` etc., not `PVR_*`; the
  Imagination driver in `/opt/mesa-jh7110` enumerates no device without `PVR_I_WANT_A_BROKEN_VULKAN_DRIVER=1`.
  Fix: `"PVR_"` added to `gpu_prefixes` in `Libraries/LibWebView/Process.cpp` (`LD_LIBRARY_PATH` is not needed: the
  ICD JSON has an absolute `library_path`). Board: compositor now gets `--platform-features=gpu_painting,ycbcr_import`,
  headless page renders correctly on the GPU. A running Ladybird must be restarted (one hub holds the old library).

### 2026-12-08 — render process crash on real sites (tweakers.net, nu.nl) with the GUI
- `thread '<unnamed>' panicked at AK/Rust/src/region.rs:68:33: mapping address space for a region failed`, from
  `libregex_rust::work_zone::with_work_zone` on a JS parser thread → "WebContent process crashed!".
- Cause: address space (Sv39 = 256 GiB). A render process already had ~179 GiB reserved (GC cage 128 GiB + 1 GiB guard
  + 32 GiB GC heap region + rest), and every parser thread reserves a "JS parse work" and a "Regex work" zone of
  16 GiB each (`1 << 34`). Also the PIE executable is mapped at 2/3 of the address space (~171 GiB), which splits it
  into 171 GiB + 83 GiB holes. Worked yesterday because the cage was 16 GiB then.
- Fix (riscv64 only): cage 128 → 64 GiB (`PrimitiveStorage.h` + mask in `LibJS/Rust/build.rs`; 8 Wasm memory32 at
  once), `LIMIT` of both work zones 16 → 4 GiB (`Libraries/{LibJS,LibRegex}/Rust/src/work_zone.rs`).
- Tooling: `/tmp/holes.py <pid>` / `/tmp/vm.py <pid...>` on the board summarise `/proc/<pid>/maps` (board awk is mawk:
  no strtonum).
- Result on the board (GUI): tweakers.net and nu.nl load, render processes at ~103–107 GiB address space instead of 179.

### 2026-12-08 — cage and work zones sized by the MMU mode at run time (user request)
- Jupiter (SpacemiT K1) is Sv39 too: all 8 cores `mmu-type = "riscv,sv39"` in `linux-7.4/.../spacemit/k1.dtsi`
  (K3/X100 also shipped as Sv39). So the small sizes are needed on both boards, but Sv48+ boards should get the full ones.
- Detection: Linux/RISC-V hands out hint-less mappings below 2^47 on Sv48/Sv57 and below 2^38 on Sv39 (kernel doc
  "Virtual Memory Layout on RISC-V Linux"), so a fresh PROT_NONE mmap ≥ 2^38 ⇒ large. Works in the sandbox (no /proc).
  C++: `address_space_is_small()` in `Libraries/LibGC/PrimitiveStorage.cpp`; Rust: `AK/Rust/src/address_space.rs`.
- Sizes: Sv39 → cage 64 GiB, JS-parse/regex work zones 4 GiB; Sv48+ → cage 4 TiB, zones 16 GiB (as x86-64).
- `PrimitiveStorage::default_cage_size()` / `cage_offset_mask()` / `mask_offset()` are functions now (constexpr off RISC-V).
  New C API `gc_primitive_storage_cage_offset_mask()`; Rust `gc::primitive_storage::cage_offset_mask()`.
- Interpreter: new `VmHead::primitive_storage_cage_offset_shift` (appended → no existing offset moves) + layout
  constant `PRIMITIVE_STORAGE_CAGE_OFFSET_IS_DYNAMIC` (1 on riscv64, where build.rs passes `None` as mask).
  `interpreter.flap`: `mask_cage_offset()` shifts by the VM value when dynamic, by the constant otherwise.
- Flap change needed: layout constants were only resolved *after* the SSA optimizations, so `if CONST == ...` was not
  folded (x86 got a runtime branch + LeftShift ran out of registers in the profiling variant).
  `ssa/optimize.rs::constant_conditions()`: constants that decide a comparison/branch on their own (looking through
  the `mov` of a `let`) are resolved early. Result: x86-64/AArch64 non-profiling assembly is identical except label
  numbers (snapshots rebaselined: labels only); the profiling variant also folds a few existing constant-vs-constant
  comparisons (e.g. in Div) — exact, shorter code. All Flap tests pass.
- riscv64 output: `ld a3, 216(s8-copy); sll; srl` per caged access.
- Board results with the run-time sizing (VisionFive 2 = Sv39 → small sizes detected: render process biggest
  reservations 65 GiB cage+guard, 28 GiB, 4 GiB zones): tweakers.net + nu.nl in the GUI without crash (99–123 GiB per
  render process). LibJS runtime: 8506 passed, 3 expected failures (only gc-moving-cells.js, JIT API) — unchanged.
  test-wasm: 47 passed, **1 failed**: `Executor/test-atomics.js` "atomic accesses can target memories other than the
  first" → "cannot allocate memory" (passed with the 128 GiB cage; the suite keeps more than 8 memory32 alive). Expected
  trade-off on Sv39; Sv48+ gets the 4 TiB cage. Wasm spec testsuite not rerun (will have more of the known
  "cannot allocate memory" failures on Sv39).

### 2026-12-08 — commit history rewritten
- No `Co-Authored-By: Claude ...` trailers (upstream commits never have them): every commit ends with
  "Developed with the help of an AI assistant." instead. Rewritten with `git filter-branch --msg-filter` (trees
  unchanged) and force-pushed: feature/risc-v-support `2dc0eb87334`, `b921bab2123` (subject shortened to 72 chars),
  `943ec9d5e77`, `873312b4a11`.
- Standalone fix branches on master for upstream: `libwebview-system-probe-late-timer` (`4d8349a0a27`) and
  `libwebview-pass-pvr-variables` (`1244bf077eb`, with a TestHelperProcessEnvironment check). Ladybird does not accept
  PRs from non-maintainers (CONTRIBUTING.md): these are for maintainers to pick up via issues / Discord.

### 2026-12-09 — JS JIT for riscv64: plan
What the JIT needs per architecture (found 2026-12-09):
- The compiler (`Libraries/LibJS/JIT/Rust`, ~81k lines) is portable except `asm/`: codegen targets the trait
  `PortableMacroAssembler` (`asm/macro_assembler.rs`, ~160 methods: moves, loads/stores on `Address`
  `[base + index*scale + disp]`, 32/64-bit ALU, overflow branches, compare+branch, select, doubles, prologue/epilogue,
  `patchable_nop`/`jump_patch`, constant pool, cell relocations). AArch64 implements it in `asm/aarch64/`
  (encoder `mod.rs` 1425 + `extended.rs` 597 + `macro_assembler.rs` 1272 lines). `asm::MacroAssembler` is picked by
  `cfg(target_arch)` in `asm/mod.rs`; `asm::Architecture` enum has X86_64/AArch64.
- Other arch spots: `codegen/named_storage.rs` (return address bytes: 0 like AArch64, `ra` is a register),
  `asm/disassembler.rs` (debug only), `Libraries/LibJS/Rust/src/jit/translate.rs` (`RegisterDump` GPR/FPR counts +
  frame pointer index), `jit/code.rs`, `jit/executable_memory.rs` (`__clear_cache` after writes: libgcc's riscv version
  calls the `riscv_flush_icache` syscall for all harts, so it works as is).
- CMake `Meta/CMake/cmake_options.cmake`: `ENABLE_JS_JIT` default only for x86_64/aarch64.
- Flap: with the JIT, the **profiling** interpreter variant is also built (`Libraries/LibJS/Rust/build.rs`, skipped
  when `!jit`), so the riscv64 Flap backend must handle the profiling variant (never built yet on riscv64).
- LibGC `PrimitiveStorage.h`: riscv64 guard is 1 GiB, but JIT typed-array accesses need `cage_guard_size >= 2^32 * 8`
  = 32 GiB (static_assert on other arches). With the JIT on riscv64 the guard must become 32 GiB (Sv39 budget: cage
  64 + guard 32 + GC heap 32 GiB; measure render processes again).

Steps:
- [x] J1. `asm/riscv64/`: encoder (RV64GC: I, M, A, F, D, C not needed) + encoding tests against GNU as
      (`riscv64-linux-gnu-as` in the container) or llvm-mc.
- [x] J2. `riscv64::MacroAssembler` implementing `PortableMacroAssembler`. RISC-V specifics: no flags (overflow
      checks via sequences: add32 → `addw` vs `add` compare; mul32 → `mul` + `sext.w` compare; add64 → sign trick),
      conditional branches reach ±4 KiB only (emit inverted branch + `jal` or relax in `finish()`), `jal` ±1 MiB,
      no select without Zicond (branch over a move), immediates 12-bit (materialize via `lui`/`addi` or constant pool),
      `jump_patch` = one 4-byte `jal x0`.
- [x] J3. Wire up: `Architecture::Riscv64`, `asm::MacroAssembler`, named_storage, RegisterDump, CMake default ON,
      cage guard 32 GiB with the JIT.
- [x] J4. Flap profiling variant on riscv64.
- [x] J5. Test: `libjs_jit` unit tests (host-only parts), `test-js-jit` / `test-js-runtime` with `LIBJS_JIT` under
      `qemu-riscv64` on the laptop (fast loop), then on the VisionFive 2.
- [x] J6. Benchmark interpreter vs JIT on the board (e.g. Kraken/Octane-style scripts with `bin/js`).
- Later: Zba/Zbb (sh1add/sh2add/sh3add, zext.w, clz/ctz) behind run-time detection (`riscv_hwprobe`).

### 2026-12-09 — J1/J2 done: riscv64 assembler for the JS JIT
- `Libraries/LibJS/JIT/Rust/src/asm/riscv64/`: `mod.rs` (encoder, `li` via the RISCVMatInt scheme, branch relaxation),
  `macro_assembler.rs` (`PortableMacroAssembler`), `disassembler.rs` (listings / `dump-asm`), `tests.rs` (encodings
  checked against GNU as 2.44, immediates simulated, relaxation, register sets).
- Registers: scratch t4/t5/t6 + ft11; allocatable t0-t2, s1, a0-a7, s2-s11, t3 (pinned by codegen: s1 = VM, s2 = frame,
  s3 = scratch); fp = s0, frame layout as on AArch64 (fp -> saved fp/ra pair, codegen addresses the frame from it).
  Prologue/epilogue are sp-relative (the tests clobber fp in the body).
- No flags: compares fused into branches; 32-bit compares sign-extend both operands (keeps signed *and* unsigned
  order); 32-bit results zero-extended (`slli/srli 32`, Zba would make it one instruction); overflow checks via exact
  64-bit results (32-bit) or slt tricks (64-bit); selects branchless (mask); floor/ceil via fcvt.l.d with rdn/rup +
  exponent check; min/max with explicit NaN path.
- Branches to unbound labels: 2 words (`FixupKind::RvBranchPair`), patched to `b<cond> target; nop` when within 4 KiB,
  else `b<!cond> +8; jal target` (+-1 MiB). Constant pool via `auipc`+load (`FixupKind::RvPcrel`).
- Compressed cells: 32-bit pool entries, new `RelocationKind::PoolCompressed` (RISC-V has no 32-bit immediates).
- No 128-bit FPRs: trait const `PortableMacroAssembler::HAS_VECTOR_FPRS` (default true), codegen's
  `emit_constant_fields_with_vector` drops the vector temp when false.
- Tests: `asm/execution_tests_riscv64.rs` = the x86 execution tests with x86 register names mapped to RISC-V registers
  of the same role (+ riscv versions of the frame/call tests + far branches). **Fast loop on the laptop with qemu**:
  ```
  S=/tmp/claude-1000/s/993877875082/scratchpad   # riscv64 sysroot copied from the container to $S/sysroot
  Meta/riscv64/build.sh sh -c 'cd Libraries/LibJS/JIT/Rust && cargo test --no-run --target riscv64gc-unknown-linux-gnu'
  qemu-riscv64 -L $S/sysroot target/riscv64gc-unknown-linux-gnu/debug/deps/libjs_jit-<hash> asm::
  ```
  (sysroot: `Meta/riscv64/build.sh sh -c 'tar -C /usr/riscv64-linux-gnu -cf - lib' | tar -C $S/sysroot -xf -`)
  Results: all 88 asm tests and 268/269 crate tests pass under qemu-riscv64 (the one failure needed a disassembler,
  added afterwards); host (x86_64) asm tests 97/97.
- **Pitfall (2026-12-09):** never run two `Meta/riscv64/build.sh` / podman containers on the repo at the same time:
  `-v $PWD:/src:Z` relabels the tree with the *newest* container's private SELinux label, and the running one then
  gets "Permission denied" everywhere (a build failed like that). Run them one after the other.

### 2026-12-09 — J3-J6 done: the JS JIT runs on the VisionFive 2
- Wired up: `Architecture::Riscv64`, `asm::MacroAssembler` alias, named_storage (return address 0 bytes), RegisterDump
  (32 GPRs/32 FPRs, fp = x8), icache flush via glibc `__riscv_flush_icache(start, end, 0)` (all harts),
  `ENABLE_JS_JIT` default ON for Linux riscv64 (`Meta/riscv64/build.sh` passes `ENABLE_JS_JIT=${ENABLE_JS_JIT:-ON}`),
  cage guard 32 GiB on riscv64 too. The Flap profiling interpreter variant built and worked without changes.
- Bugs found on the board, all fixed:
  1. **Address space**: each JIT compile thread's `Scratch` reserved 4 zones x 16 GiB; with the 64 GiB cage + 32 GiB
     guard that exhausted Sv39's 256 GiB (peak 236 GiB anon, "mapping address space for a region failed").
     `JIT/Rust/src/scratch.rs`: 2 GiB zones when `ak::address_space::address_space_is_small()`.
  2. **Lowering FPRs**: codegen took "the first 3 allocatable FPRs" as lowering registers and asserted they are the
     C argument FPRs (true on x86-64/AArch64, not on RISC-V: ft0-ft2 vs fa0-fa2). `lowering_fpr(i)` is now
     `ARGUMENT_FPRS[i]` and those are taken out of the allocatable set (same registers on x86-64/AArch64).
  3. **ToInt32 of NaN/Infinity** gave -1: `emit_float64_to_int32` relied on the truncation of NaN having a zero low
     half (x86 gives i64::MIN, AArch64 0, RISC-V `fcvt.l.d` gives i64::MAX). The slow path now maps NaN to 0.
  4. **ABI: 32-bit arguments**: the RISC-V calling convention has the *caller* sign-extend `i32`/`u32` arguments and
     the callee relies on it; JIT code keeps 32-bit values zero-extended (`"abcdef".slice(-3, -1)` gave "ab").
     `#[jit_abi]` (`LibJS/Rust/macros`) now also emits `<name>_riscv64_jit_entry` on riscv64, taking those as `u64`
     and cutting them down; `jit_function_address!` returns that entry there. (No jit_abi function returns a 32-bit
     integer, so return values need nothing.)
  5. **Sandbox violation** in ladybird-render: "disallowed syscall unknown (259)" = `riscv_flush_icache`, which the
     JIT's icache flush calls. `LibSandbox/Seccomp.cpp`: allowed in `allow_executable_memory_mappings()` (render,
     video decoder, compositor) and named in the syscall name table. nu.nl, tweakers.net, wikipedia, github load
     headless without violations.
- Tests on the board, JIT on: `test-js-runtime` **9337 passed, 3 expected failures, 0 failed** (2389 suites, 8m17s;
  this includes `gc-moving-cells.js` and all `jit/` tests). Host libjs_jit tests 381/381.
- Benchmark (`bin/js bench.js`, ms, VisionFive 2, same checksums in both modes):

  | workload      | JIT off | JIT on | speedup |
  |---------------|--------:|-------:|--------:|
  | int-loop      |   13966 |    520 |   26.9x |
  | fib           |    4109 |    123 |   33.4x |
  | float-math    |   11191 |    577 |   19.4x |
  | array-sum     |   10621 |   1040 |   10.2x |
  | typed-array   |   27448 |    564 |   48.7x |
  | objects       |   13501 |    474 |   28.5x |
  | property-poly |   10772 |    528 |   20.4x |
  | closures      |    1876 |   1032 |    1.8x |
  | string-build  |    1163 |    220 |    5.3x |
  | sort          |    5021 |   4265 |    1.2x |
  | nbody         |   20741 |   1119 |   18.5x |
  | **total**     |  120409 |  10462 |   11.5x |
- Next: browser with the JIT on real sites (tweakers.net, nu.nl) and the render-process address space with the 32 GiB
  guard; Zba/Zbb; commits.

### 2026-12-09 — Zba in the JIT, and where more speed is
- The JH7110's U74 cores have Zba and Zbb (`/proc/cpuinfo`: `rv64imafdc_..._zba_zbb`). The JIT asks the kernel via
  glibc `__riscv_hwprobe()` (vDSO, no syscall, so no seccomp change) and then emits `zext.w` (= `add.uw rd, rs, zero`,
  1 instruction instead of `slli`+`srli`) after 32-bit operations and `sh1add`-`sh3add` for scaled indexes. Without
  Zba the code is unchanged. Zbb has little to offer: the trait has no clz/ctz, integer min/max or rotates.
- A/B in one session (median of 3, ms): int-loop 520 -> 439 (-15.6%), typed-array -7.6%, array-sum -6.2%, fib -4.8%,
  property-poly -3.2%, objects -2.7%, closures -2.2%, rest < 1.5%; total -2.6%. test-js-runtime still all passes,
  no sandbox violations.
- Profile (`perf record -e cpu-clock`: the U74 has no sampling PMU interrupt, `LIBJS_JIT=perf-map`): bench.js spends
  56% in JIT code and 41% in the runtime (sort's comparator calls through `call_function_object`, etc.).
- Static counts in the JIT code of bench.js (16339 instructions): 925 `nop`s (the second word of short forward
  branches), 611 `sext.w` (32-bit compares sign-extend zero-extended values), 246 `zext.w` pairs (now 1 instruction),
  237 three-instruction constants (mostly NaN-boxing tags).
- Bigger levers, not done (they change shared code or need a relaxation pass):
  1. Keep int32 values sign-extended in registers on RISC-V (its natural form: `addw`/`addiw`/`lw` produce it), so
     compares need no `sext.w` and arithmetic no `zext.w`; box with `add.uw` against a tag register. Needs the
     trait's "32-bit operations zero-extend" contract (asm/macro_assembler.rs:100) to become per-target.
  2. Drop the `nop` of short forward branches (shrink pass, or branch islands for the far ones).
  3. Keep the int32 box tag in a pinned register instead of `lui`/`addiw`/`slli` each time.
  4. The runtime itself is built for plain rv64gc; `-march=rv64gc_zba_zbb` (C++) / `+zba,+zbb` (Rust) would help
     the other ~40%, but the binaries would then not run on cores without them.
- **Decision (user, 2026-12-09): build everything for `rv64gc_zba_zbb`.** Practically all desktop RISC-V boards have
  Zba+Zbb, so requiring them is fine. To do next session:
  - C/C++: `-march=rv64gc_zba_zbb` in `Meta/riscv64/riscv64-linux-gnu.cmake` (and the vcpkg chainload/triplet flags,
    so the ports get it too: needs a full vcpkg rebuild).
  - Rust: `-C target-feature=+zba,+zbb` for `riscv64gc-unknown-linux-gnu` (RUSTFLAGS / `.cargo/config.toml` in the
    container, or via Corrosion).
  - Then the JIT can take Zba (and Zbb) for granted: `has_zba()` could stay as a check, or assert at startup.
  - Measure again (bench.js; mind `k0s` on the board taking CPU) and run test-js-runtime.
- The Zba JIT change is committed ("LibJS: Use the Zba extension in the JIT's RISC-V code where it exists"); the
  board runs that build.

### 2026-12-21/22 — rebased onto upstream/master `1ea9a5736a9`
- Branch `feature/risc-v-support-rebased` (14 commits). Conflicts and what upstream changed under us:
  - **Primitive storage cage:** upstream now sizes the cage itself (halving from 4 TiB down to 16 GiB, 32 GiB guard,
    `LIBGC_PRIMITIVE_STORAGE_CAGE_GIB`) and masks with what it reserved (`asm_cage_offset_mask`; AArch64 pins it in
    x23). Our riscv64 cage `#if`, the build-time mask and the Flap folding were dropped; what is left is a smaller
    *largest* size on Sv39 (64 GiB, `default_largest_cage_size()` in `LibGC/PrimitiveStorage.cpp`). Flap riscv64 now
    pins the mask in s10 (where the boolean tag was; upstream removed that pinned constant).
  - **LibWebView:** upstream fixed the GPU probe timeout itself; our commit is now only `"PVR_"` in the GPU env prefixes.
  - **JS JIT trait:** upstream removed unused operations (`jump_absolute`, 64-bit neg/not/shifts, overflow branches,
    ...) and added others; the riscv64 macro assembler follows (new: `count_leading_zeros32`, `byte_swap32/64`,
    `branch_test8_memory`, `branch32_memory`, float-bit moves, `trunc_double`, `round_double_to_float/half`, encoders
    `fmv.x.w`/`fmv.w.x`). `execution_tests_riscv64.rs` regenerated from upstream's `execution_tests.rs`.
  - **Flap Tag branches** need one scratch now (upstream `ec7f1135c16`); riscv64 takes the tag immediate in the reserved
    t6. New host test `compiles_the_interpreter_for_riscv64`, because riscv64 has no snapshot and takes its contracts
    from AArch64.
  - **WebAssembly stack walk** (upstream `91fd3118250`): the wasm interpreter needs a `.Lbody` label at the end of its
    entry point (link error `undefined reference to .Lbody` otherwise); test `defines_the_start_of_the_body_on_riscv64`.
  - **libwasm_jit:** `codegen::none::generate` (used on riscv64) takes the new `options` argument.
- Build environment (not in git): `Build/vcpkg` had to move to the new baseline (`git checkout 50148a28eff`, then
  `rm Build/vcpkg/vcpkg` so it bootstraps again). The x64 **host** qtbase then failed (`xcb` test linked against
  `/usr/lib/riscv64-linux-gnu/libxcb-cursor.so`): `Meta/riscv64/riscv64-linux-gnu.cmake` set `PKG_CONFIG_LIBDIR`
  in the environment, and vcpkg includes the chainload toolchain *before* it installs the manifest, so every port,
  host ones too, inherited it. Now the toolchain sets `PKG_CONFIG_EXECUTABLE` to Debian's
  `riscv64-linux-gnu-pkg-config` instead (the riscv64 triplet still sets the variable for riscv64 ports). In an
  existing build dir remove the cached `PKG_CONFIG_EXECUTABLE` (it pointed at vcpkg's x64 pkgconf).
- Tests: host libjs_jit 432/432, flapc all pass. Board (JIT on): `test-js-runtime` **10139 passed, 3 expected
  failures, 0 failed** (2487 suites, 7m47s).
- bench.js on the board, old build (`b14aa39ceaa`) and rebased build right after each other, ms, same checksums:

  | workload      | old  | rebased |
  |---------------|-----:|--------:|
  | int-loop      |  439 |     439 |
  | fib           |  118 |     110 |
  | float-math    |  573 |     572 |
  | array-sum     |  977 |     903 |
  | typed-array   |  514 |     504 |
  | objects       |  464 |     478 |
  | property-poly |  512 |     503 |
  | closures      | 1012 |     439 |
  | string-build  |  205 |     162 |
  | sort          | 4429 |    2878 |
  | nbody         | 1116 |    1128 |

  (closures, sort and string-build gain from upstream's runtime work.)
- GUI on the board (Plasma Wayland, `~/run-ladybird.sh`): tweakers.net renders completely within a minute; youtube.com
  home page (thumbnails, avatars) within 2 minutes; a watch page (Big Buck Bunny) loads with player, comments and
  recommendations behind YouTube's consent dialog (playback not tried: no way to click over ssh). No crashes or
  sandbox violations in the logs. The old build stays on the board in `~/ladybird/Build/riscv64-b14aa39ceaa` (run it
  with `LD_LIBRARY_PATH=$O/lib:$O/vcpkg_installed/riscv64-linux-dynamic/lib`, since the RUNPATH points at
  `/src/Build/riscv64`).
