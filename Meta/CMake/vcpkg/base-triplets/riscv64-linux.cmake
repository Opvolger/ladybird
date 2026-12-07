set(VCPKG_CMAKE_SYSTEM_NAME Linux)
set(VCPKG_TARGET_ARCHITECTURE riscv64)
set(VCPKG_CRT_LINKAGE dynamic)
set(VCPKG_FIXUP_ELF_RPATH ON)

include(${CMAKE_CURRENT_LIST_DIR}/base.cmake)

# When cross-compiling on a Debian/Ubuntu multiarch host, pkg-config must find the riscv64 system libraries, not
# the host's.
cmake_host_system_information(RESULT ladybird_host_architecture QUERY OS_PLATFORM)
if (NOT ladybird_host_architecture STREQUAL "riscv64" AND EXISTS "/usr/lib/riscv64-linux-gnu/pkgconfig")
    set(ENV{PKG_CONFIG_LIBDIR} "/usr/lib/riscv64-linux-gnu/pkgconfig:/usr/share/pkgconfig")
endif()
