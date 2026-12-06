# Build the Rust NAPI library and stage it where hvigor packages native libraries.
cmake_minimum_required(VERSION 3.19)
project(rust_napi LANGUAGES C)

if(NOT OHOS_SDK_NATIVE)
    message(FATAL_ERROR "this project must be configured with the OHOS CMake toolchain (-DOHOS_SDK_NATIVE is not set)")
endif()

if(OHOS_ARCH STREQUAL "arm64-v8a")
    set(RUST_TARGET aarch64-unknown-linux-ohos)
elseif(OHOS_ARCH STREQUAL "armeabi-v7a")
    set(RUST_TARGET armv7-unknown-linux-ohos)
elseif(OHOS_ARCH STREQUAL "x86_64")
    set(RUST_TARGET x86_64-unknown-linux-ohos)
else()
    message(FATAL_ERROR "unsupported OHOS_ARCH: ${OHOS_ARCH}")
endif()

string(TOUPPER "${RUST_TARGET}" RUST_TARGET_UPPER)
string(REPLACE "-" "_" RUST_TARGET_ENV "${RUST_TARGET_UPPER}")
set(RUST_LINKER "${OHOS_SDK_NATIVE}/llvm/bin/${RUST_TARGET}-clang")
if(NOT EXISTS "${RUST_LINKER}")
    message(FATAL_ERROR "Rust linker not found: ${RUST_LINKER}")
endif()
if(WIN32)
    file(TO_NATIVE_PATH "${RUST_LINKER}" RUST_LINKER_NATIVE)
else()
    set(RUST_LINKER_NATIVE "${RUST_LINKER}")
endif()

find_program(CARGO_EXECUTABLE NAMES cargo)
if(NOT CARGO_EXECUTABLE)
    message(FATAL_ERROR "Cargo not found. Install Rust and make cargo available on PATH before starting DevEco or hapx.")
endif()

# Read the library name resolved by Cargo, including its package-name fallback.
set(RUST_MANIFEST "${CMAKE_CURRENT_SOURCE_DIR}/Cargo.toml")
if(WIN32)
    file(TO_NATIVE_PATH "${RUST_MANIFEST}" RUST_MANIFEST_NATIVE)
else()
    set(RUST_MANIFEST_NATIVE "${RUST_MANIFEST}")
endif()
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${RUST_MANIFEST}")
execute_process(
    COMMAND "${CARGO_EXECUTABLE}" metadata --format-version 1 --no-deps --offline
            --manifest-path "${RUST_MANIFEST_NATIVE}"
    WORKING_DIRECTORY "${CMAKE_CURRENT_SOURCE_DIR}"
    RESULT_VARIABLE METADATA_RESULT
    OUTPUT_VARIABLE CARGO_METADATA
    ERROR_VARIABLE METADATA_ERROR
)
if(NOT METADATA_RESULT STREQUAL "0")
    message(FATAL_ERROR "Cannot read Cargo metadata: ${METADATA_ERROR}")
endif()

# This template contains one standalone Cargo package and one cdylib.
string(JSON PACKAGE_COUNT LENGTH "${CARGO_METADATA}" packages)
if(NOT PACKAGE_COUNT EQUAL 1)
    message(FATAL_ERROR "Expected one standalone Cargo package")
endif()
string(JSON TARGET_COUNT LENGTH "${CARGO_METADATA}" packages 0 targets)
set(RUST_LIB_NAME "")
set(TARGET_INDEX 0)
while(TARGET_INDEX LESS TARGET_COUNT)
    string(JSON TARGET_KIND GET "${CARGO_METADATA}" packages 0 targets ${TARGET_INDEX} kind)
    if(TARGET_KIND MATCHES "\"cdylib\"")
        string(JSON RUST_LIB_NAME GET "${CARGO_METADATA}" packages 0 targets ${TARGET_INDEX} name)
        break()
    endif()
    math(EXPR TARGET_INDEX "${TARGET_INDEX} + 1")
endwhile()
if(NOT RUST_LIB_NAME)
    message(FATAL_ERROR "Cargo.toml must define a cdylib library target")
endif()
set(RUST_LIB_FILE "lib${RUST_LIB_NAME}.so")

# hvigor isolates each ABI/build mode; Cargo handles incremental compilation.
set(CARGO_PROFILE release)
set(CARGO_PROFILE_DIR release)
if(CMAKE_BUILD_TYPE STREQUAL "Debug")
    set(CARGO_PROFILE dev)
    set(CARGO_PROFILE_DIR debug)
endif()

set(CARGO_TARGET_DIR "${CMAKE_CURRENT_BINARY_DIR}/rust")
set(RUST_SO "${CARGO_TARGET_DIR}/${RUST_TARGET}/${CARGO_PROFILE_DIR}/${RUST_LIB_FILE}")
set(RUST_BUILD_STAMP "${CARGO_TARGET_DIR}/.cargo-build.stamp")
set(MODULE_LIBS_DIR "${CMAKE_CURRENT_SOURCE_DIR}/../../../libs/${OHOS_ARCH}")

add_custom_target(${RUST_LIB_NAME}_cargo_stamp ALL
    COMMAND ${CMAKE_COMMAND} -E make_directory "${CARGO_TARGET_DIR}"
    COMMAND ${CMAKE_COMMAND} -E remove -f "${RUST_SO}"
    COMMAND ${CMAKE_COMMAND} -E touch "${RUST_BUILD_STAMP}"
    COMMENT "Refreshing Rust build stamp for ${RUST_TARGET}"
    VERBATIM
)
add_custom_command(OUTPUT "${RUST_SO}"
    COMMAND ${CMAKE_COMMAND} -E env
            "OHOS_NDK_HOME=${OHOS_SDK_NATIVE}"
            "CARGO_TARGET_DIR=${CARGO_TARGET_DIR}"
            "CARGO_TARGET_${RUST_TARGET_ENV}_LINKER=${RUST_LINKER_NATIVE}"
            "${CARGO_EXECUTABLE}" build --lib --manifest-path "${RUST_MANIFEST_NATIVE}"
            --target "${RUST_TARGET}" --profile "${CARGO_PROFILE}"
    COMMAND ${CMAKE_COMMAND} -E touch "${RUST_BUILD_STAMP}"
    DEPENDS "${RUST_BUILD_STAMP}" "${RUST_MANIFEST}"
    WORKING_DIRECTORY "${CMAKE_CURRENT_SOURCE_DIR}"
    COMMENT "Building Rust NAPI library for ${RUST_TARGET}"
    VERBATIM
)
add_custom_target(${RUST_LIB_NAME}_cargo ALL
    DEPENDS "${RUST_SO}"
)
add_dependencies(${RUST_LIB_NAME}_cargo ${RUST_LIB_NAME}_cargo_stamp)

add_custom_command(OUTPUT "${MODULE_LIBS_DIR}/${RUST_LIB_FILE}"
    COMMAND ${CMAKE_COMMAND} -E make_directory "${MODULE_LIBS_DIR}"
    COMMAND ${CMAKE_COMMAND} -E copy_if_different "${RUST_SO}" "${MODULE_LIBS_DIR}/${RUST_LIB_FILE}"
    DEPENDS "${RUST_SO}"
    VERBATIM
)
add_custom_target(${RUST_LIB_NAME}_stage ALL
    DEPENDS "${MODULE_LIBS_DIR}/${RUST_LIB_FILE}"
)
add_dependencies(${RUST_LIB_NAME}_stage ${RUST_LIB_NAME}_cargo)

add_library(${RUST_LIB_NAME} SHARED IMPORTED)
set_target_properties(${RUST_LIB_NAME} PROPERTIES IMPORTED_LOCATION "${RUST_SO}")
add_dependencies(${RUST_LIB_NAME} ${RUST_LIB_NAME}_cargo)
