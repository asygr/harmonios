cmake_minimum_required(VERSION 3.16)
project(MultiGuestKernelProbe LANGUAGES CXX ASM)
set(CMAKE_CXX_STANDARD 17)
if(NOT DEFINED HM_ROOT)
    message(FATAL_ERROR "HM_ROOT is required")
endif()
set(HM_RUNTIME_ARCHIVE "${HM_ROOT}/hmruntime/.cxx/default/default/debug/arm64-v8a/rust/aarch64-unknown-linux-ohos/release/libharmonios_runtime.a")
if(NOT EXISTS "${HM_RUNTIME_ARCHIVE}")
    message(FATAL_ERROR "Build/preserve the audited OHOS Rust runtime archive first")
endif()
add_library(multiguest_kernel SHARED
    "${HM_ROOT}/tests/native_multiguest_kernel.cpp"
    "${HM_ROOT}/tests/multiguest_kernel/napi.cpp"
    "${HM_ROOT}/tests/multiguest_kernel/session.cpp"
    "${HM_ROOT}/native/platform/execution_probe/session_state.cpp"
    "${HM_ROOT}/native/platform/execution_probe/signal_router.cpp"
    "${HM_ROOT}/native/platform/execution_probe/input.cpp"
    "${HM_ROOT}/tests/multiguest_kernel/signed_alias.cpp"
    "${HM_ROOT}/tests/multiguest_kernel/signed_probe_mapping.cpp"
    "${HM_ROOT}/native/platform/signed_guest_view.cpp"
    "${HM_ROOT}/native/platform/guest_network.cpp"
    "${HM_ROOT}/native/platform/guest_files.cpp"
    "${HM_ROOT}/native/platform/rootfs_pack.cpp")
target_compile_definitions(multiguest_kernel PRIVATE HM_MULTIGUEST_NAPI=1 HM_SIGNAL_ROUTER_PIN_MODULE=1)
target_include_directories(multiguest_kernel PRIVATE
    "${HM_ROOT}/native/include" "${HM_ROOT}/native/platform")
target_link_options(multiguest_kernel PRIVATE "-Wl,--gc-sections")
target_link_libraries(multiguest_kernel PRIVATE "${HM_RUNTIME_ARCHIVE}" libace_napi.z.so libhilog_ndk.z.so dl m)

add_library(hm_guest_alias_fixture SHARED "${HM_ROOT}/tests/multiguest_kernel/alias_fixture.cpp")
target_compile_options(hm_guest_alias_fixture PRIVATE -fno-stack-protector -fno-exceptions -fno-rtti)

if(EXISTS "${HM_ROOT}/artifacts/multiguest-macho/packed_bootstrap.S")
    add_library(hm_guest_macho_fixture SHARED "${HM_ROOT}/artifacts/multiguest-macho/packed_bootstrap.S")
    set_target_properties(hm_guest_macho_fixture PROPERTIES LINKER_LANGUAGE CXX)
    add_dependencies(multiguest_kernel hm_guest_macho_fixture)
    target_link_options(hm_guest_macho_fixture PRIVATE "-Wl,-T,${HM_ROOT}/artifacts/multiguest-macho/packed_bootstrap.ld")
    set_property(TARGET hm_guest_macho_fixture APPEND PROPERTY LINK_DEPENDS "${HM_ROOT}/artifacts/multiguest-macho/packed_bootstrap.ld")
    target_sources(multiguest_kernel PRIVATE "${HM_ROOT}/tests/multiguest_macho/runner.cpp")
    target_compile_definitions(multiguest_kernel PRIVATE HM_MULTIGUEST_MACHO=1)
endif()

if(HM_CACHE_LEAF_PROBE)
    target_sources(multiguest_kernel PRIVATE "${HM_ROOT}/tests/multiguest_kernel/apple_cache_leaf.cpp")
    target_compile_definitions(multiguest_kernel PRIVATE HM_CACHE_LEAF_PROBE=1)
endif()

if(HM_CACHE_MEMORY_PROBE)
    target_sources(multiguest_kernel PRIVATE
        "${HM_ROOT}/tests/multiguest_kernel/cache_memory.cpp"
        "${HM_ROOT}/tests/multiguest_kernel/objc_views.cpp"
        "${HM_ROOT}/native/platform/cache_image.cpp"
        "${HM_ROOT}/native/platform/target_image.cpp"
        "${HM_ROOT}/native/platform/data_pager.cpp"
        "${HM_ROOT}/native/platform/data_pager_reclaim.cpp"
        "${HM_ROOT}/native/platform/data_pager_stats.cpp"
        "${HM_ROOT}/native/platform/objc_aot.cpp"
        "${HM_ROOT}/native/abi/pac_sign.S")
    target_compile_definitions(multiguest_kernel PRIVATE HM_CACHE_MEMORY_PROBE=1 HM_HAS_IOS_CACHE=1 HM_HAS_AOT_TARGET=1)
    target_link_options(multiguest_kernel PRIVATE
        "-L${HM_ROOT}/artifacts/ios27-aot" "-Wl,--no-as-needed" "-lhm_ioscache" "-Wl,--as-needed"
        "-Wl,--exclude-libs,ALL" "-Wl,--version-script=${HM_ROOT}/tests/multiguest_kernel/exports.map")
    set_property(TARGET multiguest_kernel APPEND PROPERTY LINK_DEPENDS "${HM_ROOT}/tests/multiguest_kernel/exports.map")
endif()

if(HM_CACHE_MEMORY_PROBE)
    # Reuse audited generated dyld bytes; no firmware extraction or cache build.
    set(HM_DYLD_DIR "${HM_ROOT}/hmruntime/.cxx/default/default/debug/arm64-v8a/apple-dyld")
    file(READ "${HM_DYLD_DIR}/packed_dyld.S" HM_DYLD_ASM)
    string(REPLACE ".hidden hm_dyld_image" "" HM_DYLD_ASM "${HM_DYLD_ASM}")
    string(REPLACE ".hidden hm_dyld_original" "" HM_DYLD_ASM "${HM_DYLD_ASM}")
    file(WRITE "${CMAKE_CURRENT_BINARY_DIR}/probe_dyld.S" "${HM_DYLD_ASM}")
    set(HM_OBJC_DIR "${HM_ROOT}/hmruntime/.cxx/default/default/debug/arm64-v8a/objc-trampolines")
    file(READ "${HM_OBJC_DIR}/objc_trampolines.S" HM_OBJC_ASM)
    string(REGEX REPLACE "\\.hidden hm_objc_[a-zA-Z0-9_]+" "" HM_OBJC_ASM "${HM_OBJC_ASM}")
    file(WRITE "${CMAKE_CURRENT_BINARY_DIR}/probe_objc.S" "${HM_OBJC_ASM}")
    add_library(hm_guest_dyld_fixture SHARED "${CMAKE_CURRENT_BINARY_DIR}/probe_dyld.S" "${CMAKE_CURRENT_BINARY_DIR}/probe_objc.S")
    set_target_properties(hm_guest_dyld_fixture PROPERTIES LINKER_LANGUAGE CXX)
    target_link_options(hm_guest_dyld_fixture PRIVATE "-Wl,-T,${HM_DYLD_DIR}/packed_dyld.ld" "-Wl,-T,${HM_OBJC_DIR}/objc_trampolines.ld")
    set_property(TARGET hm_guest_dyld_fixture APPEND PROPERTY LINK_DEPENDS "${HM_DYLD_DIR}/packed_dyld.ld" "${HM_OBJC_DIR}/objc_trampolines.ld")
    target_compile_definitions(multiguest_kernel PRIVATE HM_HAS_BOOT_DYLD=1 HM_HAS_OBJC_AOT=1)
    target_include_directories(multiguest_kernel PRIVATE "${HM_DYLD_DIR}" "${HM_OBJC_DIR}" "${HM_ROOT}/artifacts/multiguest-macho")
    target_link_libraries(multiguest_kernel PRIVATE hm_guest_dyld_fixture)
endif()
