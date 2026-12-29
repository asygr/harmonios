cmake_minimum_required(VERSION 3.22.1)
project(HarmoniosAndroidRuntime LANGUAGES C CXX ASM)
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

get_filename_component(HM_ROOT "${CMAKE_CURRENT_SOURCE_DIR}/../../../../.." ABSOLUTE)
find_program(CARGO_EXECUTABLE cargo HINTS "$ENV{HOME}/.cargo/bin" REQUIRED)

if(NOT ANDROID_ABI STREQUAL "arm64-v8a")
    message(FATAL_ERROR "Harmonios Android currently supports arm64-v8a only (got ${ANDROID_ABI})")
endif()
set(HM_RUST_TARGET aarch64-linux-android)

set(HM_CARGO_DIR "${HM_ROOT}/runtime/target")
set(HM_RUST_LIBRARY "${HM_CARGO_DIR}/${HM_RUST_TARGET}/release/libharmonios_runtime.a")
file(GLOB_RECURSE HM_RUST_SOURCES CONFIGURE_DEPENDS "${HM_ROOT}/runtime/src/*.rs")
file(GLOB_RECURSE HM_FORMAT_SOURCES CONFIGURE_DEPENDS "${HM_ROOT}/crates/harmonios-format/src/*.rs")
file(GLOB_RECURSE HM_METAL_SOURCES CONFIGURE_DEPENDS
    "${HM_ROOT}/external_refs/metal2vulkan/crates/*/src/*.rs"
    "${HM_ROOT}/external_refs/metal2vulkan/crates/*/Cargo.toml")

get_filename_component(HM_NDK_BIN "${CMAKE_C_COMPILER}" DIRECTORY)
set(HM_ANDROID_CLANG "${HM_NDK_BIN}/aarch64-linux-android${ANDROID_PLATFORM_LEVEL}-clang")
if(NOT EXISTS "${HM_ANDROID_CLANG}")
    set(HM_ANDROID_CLANG "${CMAKE_C_COMPILER}")
endif()
set(HM_ANDROID_CLANGXX "${HM_NDK_BIN}/aarch64-linux-android${ANDROID_PLATFORM_LEVEL}-clang++")
if(NOT EXISTS "${HM_ANDROID_CLANGXX}")
    set(HM_ANDROID_CLANGXX "${CMAKE_CXX_COMPILER}")
endif()

add_custom_command(OUTPUT "${HM_RUST_LIBRARY}"
    COMMAND "${CMAKE_COMMAND}" -E env
        "RUSTC_WRAPPER="
        "CARGO_TARGET_DIR=${HM_CARGO_DIR}"
        "CC_aarch64_linux_android=${HM_ANDROID_CLANG}"
        "CXX_aarch64_linux_android=${HM_ANDROID_CLANGXX}"
        "AR_aarch64_linux_android=${HM_NDK_BIN}/llvm-ar"
        "CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=${HM_ANDROID_CLANG}"
        "${CARGO_EXECUTABLE}" build --manifest-path "${HM_ROOT}/runtime/Cargo.toml"
        --target "${HM_RUST_TARGET}" --release --lib --locked
    DEPENDS ${HM_RUST_SOURCES} ${HM_METAL_SOURCES} ${HM_FORMAT_SOURCES}
        "${HM_ROOT}/crates/harmonios-format/Cargo.toml"
        "${HM_ROOT}/runtime/Cargo.toml" "${HM_ROOT}/runtime/Cargo.lock"
    COMMENT "Building Rust Mach-O runtime for ${HM_RUST_TARGET}" VERBATIM)
add_custom_target(harmonios_rust_build DEPENDS "${HM_RUST_LIBRARY}")
add_library(harmonios_runtime STATIC IMPORTED)
set_target_properties(harmonios_runtime PROPERTIES IMPORTED_LOCATION "${HM_RUST_LIBRARY}")
add_dependencies(harmonios_runtime harmonios_rust_build)

file(GLOB_RECURSE HM_TOOL_SOURCES CONFIGURE_DEPENDS "${HM_ROOT}/tools/converter/src/*.rs")
set(HM_TOOL_COMMAND "${CMAKE_COMMAND}" -E env "RUSTC_WRAPPER="
    "${CARGO_EXECUTABLE}" run --quiet --locked
    --manifest-path "${HM_ROOT}/tools/converter/Cargo.toml" --)
if(DEFINED ENV{HARMONIOS_TOOLS_BINARY})
    set(HM_TOOL_COMMAND "$ENV{HARMONIOS_TOOLS_BINARY}")
endif()
list(APPEND HM_TOOL_SOURCES "${HM_ROOT}/tools/converter/Cargo.toml" "${HM_ROOT}/tools/converter/Cargo.lock")

set(HM_EXECUTION_PROBE_SOURCES
    "${HM_ROOT}/native/platform/execution_probe.cpp"
    "${HM_ROOT}/native/platform/execution_probe/audit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/darwin_dispatch.cpp"
    "${HM_ROOT}/native/platform/execution_probe/execute.cpp"
    "${HM_ROOT}/native/platform/execution_probe/input.cpp"
    "${HM_ROOT}/native/platform/execution_probe/display.cpp"
    "${HM_ROOT}/native/platform/execution_probe/probe_agent.cpp"
    "${HM_ROOT}/native/platform/execution_probe/result.cpp"
    "${HM_ROOT}/native/platform/execution_probe/scene.cpp"
    "${HM_ROOT}/native/platform/execution_probe/scene_events.cpp"
    "${HM_ROOT}/native/platform/execution_probe/scene_guard.cpp"
    "${HM_ROOT}/native/platform/execution_probe/scene_render.cpp"
    "${HM_ROOT}/native/platform/execution_probe/scene_refresh.cpp"
    "${HM_ROOT}/native/platform/execution_probe/scene_runtime.cpp"
    "${HM_ROOT}/native/platform/execution_probe/signal.cpp"
    "${HM_ROOT}/native/platform/execution_probe/state.cpp"
    "${HM_ROOT}/native/platform/execution_probe/session_state.cpp"
    "${HM_ROOT}/native/platform/execution_probe/signal_router.cpp"
    "${HM_ROOT}/native/platform/execution_probe/syscall.cpp"
    "${HM_ROOT}/native/platform/execution_probe/text_editing.cpp"
    "${HM_ROOT}/native/platform/execution_probe/webkit_bridge.cpp"
    "${HM_ROOT}/native/platform/execution_probe/jsvm_bridge.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kit_bridges.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/common/kit_common.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/avcodec/avcodec_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/haptics/haptics_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/iconservices/iconservices_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/audio/audio_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/audio/audio_kit_unit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/audio/audio_kit_player.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/notifications/notifications_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/location/location_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/motion/motion_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/cloudkit/cloudkit_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/photos/photos_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/localauth/localauth_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/storekit/storekit_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/bluetooth/bluetooth_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/control_center/control_center_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/foundation/foundation_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/opengles/opengles_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/document_picker/document_picker_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/drag/drag_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/share/share_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/network/dns_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/network/urlsession_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/kits/security/security_kit.cpp"
    "${HM_ROOT}/native/platform/execution_probe/workers.cpp"
)

set(HM_NATIVE_SOURCES
    "${CMAKE_CURRENT_SOURCE_DIR}/jni_init.cpp"
    "${CMAKE_CURRENT_SOURCE_DIR}/android_wx_loader.cpp"
    ${HM_EXECUTION_PROBE_SOURCES}
    "${HM_ROOT}/native/platform/cache_image.cpp"
    "${HM_ROOT}/native/platform/code_signature.cpp"
    "${HM_ROOT}/native/platform/guest_files.cpp"
    "${HM_ROOT}/native/platform/rootfs_pack.cpp"
    "${HM_ROOT}/native/platform/signed_guest_view.cpp"
    "${HM_ROOT}/native/platform/vthread_pool.cpp"
    "${HM_ROOT}/native/platform/vthread_switch.S"
    "${HM_ROOT}/native/platform/guest_session_owner.cpp"
    "${HM_ROOT}/native/platform/guest_registry.cpp"
    "${HM_ROOT}/native/platform/vpm_daemons.cpp"
    "${HM_ROOT}/native/platform/vpm_camera_bridge.cpp"
    "${HM_ROOT}/native/platform/vpm_camera_encoder.cpp"
    "${HM_ROOT}/native/platform/vpm_hardware_bridge.cpp"
    "${HM_ROOT}/native/platform/vpm_simulator.cpp"
    "${HM_ROOT}/native/platform/vpm_simulator_prewarm.cpp"
    "${HM_ROOT}/native/platform/vpm_simulator_launch.cpp"
    "${HM_ROOT}/native/platform/vpm_simulator_diag.cpp"
    "${HM_ROOT}/native/platform/guest_network.cpp"
    "${HM_ROOT}/native/platform/execution/core/code_registry.cpp"
    "${HM_ROOT}/native/platform/execution/core/guest_semantics.cpp"
    "${HM_ROOT}/native/platform/execution/core/execution_dispatcher.cpp"
    "${HM_ROOT}/native/platform/execution/bridge/signal_pivot.S"
    "${HM_ROOT}/native/platform/execution/bridge/context_switch.S"
    "${HM_ROOT}/native/platform/execution/bridge/native_call.S"
    "${HM_ROOT}/native/platform/objc_aot.cpp"
    "${HM_ROOT}/native/platform/data_pager.cpp"
    "${HM_ROOT}/native/platform/data_pager_reclaim.cpp"
    "${HM_ROOT}/native/platform/data_pager_stats.cpp"
    "${HM_ROOT}/native/platform/mem_probe.cpp"
    "${HM_ROOT}/native/platform/ios_boot_loader.cpp"
    "${HM_ROOT}/native/platform/target_image.cpp"
    "${HM_ROOT}/native/graphics/harmony_surface.cpp"
    "${HM_ROOT}/native/graphics/frame_diagnostics.cpp"
    "${HM_ROOT}/native/graphics/ca_context_registry.cpp"
    "${HM_ROOT}/native/graphics/metal_objc_bridge.cpp"
    "${HM_ROOT}/native/graphics/metal_objc_device.cpp"
    "${HM_ROOT}/native/graphics/metal_objc_resources.cpp"
    "${HM_ROOT}/native/graphics/metal_objc_encoders.cpp"
    "${HM_ROOT}/native/abi/pac_probe.S"
    "${HM_ROOT}/native/abi/guest_stack.S"
    "${HM_ROOT}/native/abi/pac_sign.S"
    "${HM_ROOT}/native/abi/scene_trampoline.S"
    "${HM_ROOT}/native/abi/direct_call_stub.S"
    "${HM_ROOT}/native/abi/fast_svc_entry.S"
)

set(HM_PACKED_PROBE "${CMAKE_CURRENT_BINARY_DIR}/packed_probe.S")
add_custom_command(OUTPUT "${HM_PACKED_PROBE}"
    COMMAND ${HM_TOOL_COMMAND} pack-probe
        "${HM_ROOT}/tests/fixtures/return42.macho" "${HM_PACKED_PROBE}"
    DEPENDS ${HM_TOOL_SOURCES} "${HM_ROOT}/tests/fixtures/return42.macho" VERBATIM)
list(APPEND HM_NATIVE_SOURCES "${HM_PACKED_PROBE}")

set(HM_DARWIN_DIR "${CMAKE_CURRENT_BINARY_DIR}/darwin")
add_custom_command(OUTPUT "${HM_DARWIN_DIR}/darwin_probes.S" "${HM_DARWIN_DIR}/darwin_probes.h"
    COMMAND ${HM_TOOL_COMMAND} pack-darwin-probe "${HM_DARWIN_DIR}"
    DEPENDS ${HM_TOOL_SOURCES} VERBATIM)
list(APPEND HM_NATIVE_SOURCES "${HM_DARWIN_DIR}/darwin_probes.S" "${HM_DARWIN_DIR}/darwin_probes.h")

set(HM_BOOTSTRAP_DIR "${CMAKE_CURRENT_BINARY_DIR}/bootstrap")
add_custom_command(OUTPUT "${HM_BOOTSTRAP_DIR}/bootstrap.macho"
    COMMAND ${HM_TOOL_COMMAND} make-bootstrap-fixture "${HM_BOOTSTRAP_DIR}"
        --clang "${HM_ANDROID_CLANG}" --objcopy "${HM_NDK_BIN}/llvm-objcopy"
    DEPENDS ${HM_TOOL_SOURCES} VERBATIM)
add_custom_command(OUTPUT "${HM_BOOTSTRAP_DIR}/packed_bootstrap.S" "${HM_BOOTSTRAP_DIR}/packed_bootstrap.h"
        "${HM_BOOTSTRAP_DIR}/packed_bootstrap.ld"
    COMMAND ${HM_TOOL_COMMAND} pack-macho
        "${HM_BOOTSTRAP_DIR}/bootstrap.macho" "${HM_BOOTSTRAP_DIR}" --role bootstrap
    DEPENDS "${HM_BOOTSTRAP_DIR}/bootstrap.macho" ${HM_TOOL_SOURCES} ${HM_RUST_SOURCES} VERBATIM)
list(APPEND HM_NATIVE_SOURCES "${HM_BOOTSTRAP_DIR}/packed_bootstrap.S" "${HM_BOOTSTRAP_DIR}/packed_bootstrap.h")

set(HM_CACHE_ELF "${HM_ROOT}/artifacts/ios27-aot/libhm_ioscache.so")
set(HM_SHARED_CACHE "${HM_ROOT}/artifacts/ios27-system/cache/dyld_shared_cache_arm64e")
if(NOT EXISTS "${HM_SHARED_CACHE}" AND EXISTS "${HM_CACHE_ELF}")
    set(HM_SHARED_CACHE "${HM_CACHE_ELF}")
endif()

set(HM_APPLE_DYLD "${HM_ROOT}/artifacts/ios27-system/bootstrap/dyld")
if(NOT EXISTS "${HM_APPLE_DYLD}")
    set(HM_APPLE_DYLD "${HM_ROOT}/runtime/sysroot/usr/lib/dyld")
endif()
if(EXISTS "${HM_APPLE_DYLD}" AND EXISTS "${HM_SHARED_CACHE}")
    set(HM_DYLD_DIR "${CMAKE_CURRENT_BINARY_DIR}/apple-dyld")
    add_custom_command(OUTPUT "${HM_DYLD_DIR}/packed_dyld.S" "${HM_DYLD_DIR}/packed_dyld.h"
            "${HM_DYLD_DIR}/packed_dyld.ld"
        COMMAND ${HM_TOOL_COMMAND} prepare-bootstrap
            "${HM_APPLE_DYLD}" "${HM_SHARED_CACHE}" "${HM_DYLD_DIR}"
        DEPENDS "${HM_APPLE_DYLD}" "${HM_SHARED_CACHE}" ${HM_TOOL_SOURCES} ${HM_RUST_SOURCES} VERBATIM)
    list(APPEND HM_NATIVE_SOURCES "${HM_DYLD_DIR}/packed_dyld.S" "${HM_DYLD_DIR}/packed_dyld.h")
endif()

set(HM_OBJC_DYLIB "${HM_ROOT}/artifacts/ios27-system/usr/lib/libobjc-trampolines.dylib")
if(NOT EXISTS "${HM_OBJC_DYLIB}")
    set(HM_OBJC_DYLIB "${HM_ROOT}/artifacts/staged-sysroot/usr/lib/libobjc-trampolines.dylib")
endif()
if(EXISTS "${HM_OBJC_DYLIB}")
    set(HM_OBJC_DIR "${CMAKE_CURRENT_BINARY_DIR}/objc-trampolines")
    add_custom_command(OUTPUT "${HM_OBJC_DIR}/objc_trampolines.S"
            "${HM_OBJC_DIR}/objc_trampolines.h" "${HM_OBJC_DIR}/objc_trampolines.ld"
        COMMAND ${HM_TOOL_COMMAND} pack-objc-trampolines
            "${HM_OBJC_DYLIB}" "${HM_OBJC_DIR}"
        DEPENDS "${HM_OBJC_DYLIB}" ${HM_TOOL_SOURCES} VERBATIM)
    list(APPEND HM_NATIVE_SOURCES "${HM_OBJC_DIR}/objc_trampolines.S")
endif()

option(HM_ANDROID_LINK_IOSCACHE "Link libhm_ioscache.so directly into libharmonios.so" ON)

add_library(harmonios SHARED ${HM_NATIVE_SOURCES})
set_source_files_properties("${HM_ROOT}/native/graphics/frame_diagnostics.cpp"
    PROPERTIES COMPILE_OPTIONS "-O2")
target_compile_definitions(harmonios PRIVATE
    _GNU_SOURCE
    HM_SIGNAL_ROUTER_PIN_MODULE=1
    HM_HAS_AOT_TARGET=1
)
if(CMAKE_BUILD_TYPE STREQUAL "Debug")
    target_compile_options(harmonios PRIVATE -O2 -fno-omit-frame-pointer)
endif()
if(NOT DEFINED ENV{HM_CA_NO_PENDING_BITMAP})
    target_compile_definitions(harmonios PRIVATE HM_CA_PENDING_BITMAP_PROBE)
endif()

target_include_directories(harmonios PRIVATE
    "${HM_DARWIN_DIR}"
    "${HM_BOOTSTRAP_DIR}"
    "${HM_ROOT}/native/include"
    "${HM_ROOT}/native/platform"
    "${HM_ROOT}/native/platform/execution_probe"
    "${HM_ROOT}/native/graphics"
    "${CMAKE_CURRENT_SOURCE_DIR}"
)
target_link_options(harmonios PRIVATE "-Wl,-T,${HM_BOOTSTRAP_DIR}/packed_bootstrap.ld")
set_property(TARGET harmonios APPEND PROPERTY LINK_DEPENDS "${HM_BOOTSTRAP_DIR}/packed_bootstrap.ld")

if(DEFINED HM_OBJC_DIR)
    target_include_directories(harmonios PRIVATE "${HM_OBJC_DIR}")
    target_compile_definitions(harmonios PRIVATE HM_HAS_OBJC_AOT=1)
    target_link_options(harmonios PRIVATE "-Wl,-T,${HM_OBJC_DIR}/objc_trampolines.ld")
    set_property(TARGET harmonios APPEND PROPERTY LINK_DEPENDS "${HM_OBJC_DIR}/objc_trampolines.ld")
endif()

if(DEFINED HM_DYLD_DIR)
    target_include_directories(harmonios PRIVATE "${HM_DYLD_DIR}")
    target_compile_definitions(harmonios PRIVATE HM_HAS_BOOT_DYLD=1)
    target_link_options(harmonios PRIVATE "-Wl,-T,${HM_DYLD_DIR}/packed_dyld.ld")
    set_property(TARGET harmonios APPEND PROPERTY LINK_DEPENDS "${HM_DYLD_DIR}/packed_dyld.ld")
endif()

# On Android, libhm_ioscache.so and libhm_iosboot.so are resolved dynamically at guest
# launch time (from an optional Split APK or $HM_SYSROOT/* generated by on-device IPSW
# import), so libharmonios.so stays standalone with zero DT_NEEDED.
target_compile_definitions(harmonios PRIVATE HM_HAS_IOS_CACHE=1 HM_HAS_DYNAMIC_IOS_BOOT=1)

target_link_libraries(harmonios PRIVATE
    harmonios_runtime
    android
    log
    dl
    m
)
target_link_options(harmonios PRIVATE "-Wl,--exclude-libs,ALL" "-Wl,-z,max-page-size=16384")

# Optional bundled AOT guest target (defaults to Calculator for Phase 2 bring-up).
set(HM_ANDROID_GUEST_APP "${HM_ROOT}/apps/guest_calculator_00f4e2fd" CACHE PATH
    "Staged guest app directory whose target/executable is packed into libhm_target.so")
set(HM_TARGET_IMAGE "${HM_ANDROID_GUEST_APP}/src/main/resources/rawfile/target/executable")
if(EXISTS "${HM_TARGET_IMAGE}" AND EXISTS "${HM_SHARED_CACHE}")
    set(HM_TARGET_AOT_DIR "${CMAKE_CURRENT_BINARY_DIR}/guest-target")
    add_custom_command(OUTPUT "${HM_TARGET_AOT_DIR}/packed_target.S"
            "${HM_TARGET_AOT_DIR}/packed_target.h"
            "${HM_TARGET_AOT_DIR}/packed_target.ld"
        COMMAND ${HM_TOOL_COMMAND} pack-macho "${HM_TARGET_IMAGE}" "${HM_TARGET_AOT_DIR}"
        DEPENDS ${HM_TOOL_SOURCES} "${HM_TARGET_IMAGE}" "${HM_SHARED_CACHE}" VERBATIM)
    add_library(hm_target SHARED
        "${HM_ROOT}/native/platform/target_descriptor.cpp"
        "${CMAKE_CURRENT_SOURCE_DIR}/target_data_anchor.cpp"
        "${HM_TARGET_AOT_DIR}/packed_target.S")
    target_include_directories(hm_target PRIVATE
        "${HM_TARGET_AOT_DIR}"
        "${HM_ROOT}/native/platform")
    target_link_options(hm_target PRIVATE
        "-Wl,-T,${HM_TARGET_AOT_DIR}/packed_target.ld"
        "-Wl,-z,max-page-size=16384")
    set_property(TARGET hm_target APPEND PROPERTY LINK_DEPENDS "${HM_TARGET_AOT_DIR}/packed_target.ld")
    target_link_libraries(hm_target PRIVATE harmonios log)
endif()

# Bundled Mesa Turnip (Adreno Vulkan 1.4) loader via libadrenotools.
set(HM_ADRENOTOOLS_DIR "${HM_ROOT}/external_refs/libadrenotools")
if(EXISTS "${HM_ADRENOTOOLS_DIR}/CMakeLists.txt")
    add_subdirectory("${HM_ADRENOTOOLS_DIR}" "${CMAKE_CURRENT_BINARY_DIR}/libadrenotools")
    add_library(hm_vk_turnip SHARED "${CMAKE_CURRENT_SOURCE_DIR}/vk_turnip_shim.cpp")
    target_link_libraries(hm_vk_turnip PRIVATE adrenotools log dl)
    target_link_options(hm_vk_turnip PRIVATE "-Wl,-z,max-page-size=16384")
    add_dependencies(hm_vk_turnip main_hook file_redirect_hook gsl_alloc_hook hook_impl)
endif()
