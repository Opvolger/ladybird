# CMake toolchain file for cross-compiling Ladybird to riscv64 Linux with Debian's cross toolchain
# (crossbuild-essential-riscv64) and riscv64 multiarch packages. Chainloaded by vcpkg's toolchain file:
#   -DVCPKG_CHAINLOAD_TOOLCHAIN_FILE=Meta/riscv64/riscv64-linux-gnu.cmake
set(CMAKE_SYSTEM_NAME Linux)
set(CMAKE_SYSTEM_PROCESSOR riscv64)

set(CMAKE_C_COMPILER riscv64-linux-gnu-gcc)
set(CMAKE_CXX_COMPILER riscv64-linux-gnu-g++)
set(CMAKE_AR riscv64-linux-gnu-ar CACHE FILEPATH "")
set(CMAKE_RANLIB riscv64-linux-gnu-ranlib CACHE FILEPATH "")
set(CMAKE_STRIP riscv64-linux-gnu-strip CACHE FILEPATH "")

# Run riscv64 programs that the build wants to execute (try_run, tests) under qemu-user, if present.
find_program(QEMU_RISCV64 qemu-riscv64)
if (QEMU_RISCV64)
    set(CMAKE_CROSSCOMPILING_EMULATOR "${QEMU_RISCV64};-L;/usr/riscv64-linux-gnu")
endif()

# Rust code goes to the same target.
set(RUST_TARGET_TRIPLE riscv64gc-unknown-linux-gnu CACHE INTERNAL "Rust target triple")

# Find riscv64 system libraries through pkg-config's multiarch directory only.
set(ENV{PKG_CONFIG_LIBDIR} "/usr/lib/riscv64-linux-gnu/pkgconfig:/usr/share/pkgconfig")
set(ENV{PKG_CONFIG_PATH} "")
