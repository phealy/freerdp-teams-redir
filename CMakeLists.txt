cmake_minimum_required(VERSION 3.20)
project(teams-redir C)

find_package(PkgConfig REQUIRED)
pkg_check_modules(FREERDP REQUIRED IMPORTED_TARGET freerdp3 winpr3)
include(CheckIncludeFile)
set(CMAKE_REQUIRED_INCLUDES ${FREERDP_INCLUDE_DIRS})
check_include_file(freerdp/wts_services.h HAVE_FREERDP_WTS_SERVICES)
if(HAVE_FREERDP_WTS_SERVICES)
  include(CheckCSourceCompiles)
  check_c_source_compiles("#include <freerdp/wts_services.h>
    int main(void) {
      IWTSBitmapRenderService* service = 0;
      (void)service->lpVtbl->GetMappedRenderer;
      return 0;
    }" HAVE_FREERDP_BITMAP_RENDER_SERVICE)
  if(NOT HAVE_FREERDP_BITMAP_RENDER_SERVICE)
    set(HAVE_FREERDP_WTS_SERVICES OFF)
  endif()
endif()
pkg_check_modules(SWSCALE QUIET IMPORTED_TARGET libswscale libavutil)
if(NOT SWSCALE_FOUND)
  set(HAVE_FREERDP_WTS_SERVICES OFF)
endif()
find_package(Threads REQUIRED)
option(TEAMS_REDIR_CODEC_WORKERS "Build optional isolated Linux hardware codecs" OFF)
set(CODEC_WORKERS_ENABLED 0)
if(TEAMS_REDIR_CODEC_WORKERS AND CMAKE_SYSTEM_NAME STREQUAL "Linux")
  set(CODEC_WORKERS_ENABLED 1)
  pkg_check_modules(CODEC_WORKER QUIET IMPORTED_TARGET libavcodec libavutil)
  if(CODEC_WORKER_FOUND)
    add_executable(teams-redir-codec shim/codec_worker.c)
    set_target_properties(teams-redir-codec PROPERTIES C_STANDARD 11)
    target_compile_options(teams-redir-codec PRIVATE -Wall -Wextra -Werror)
    target_link_libraries(teams-redir-codec PRIVATE PkgConfig::CODEC_WORKER)
    install(TARGETS teams-redir-codec RUNTIME DESTINATION lib/freerdp3)
  else()
    message(WARNING "FFmpeg not found: isolated hardware video unavailable; using software")
  endif()
endif()
set(CODEC_WORKER_CONFIG ${CMAKE_BINARY_DIR}/codec-workers.config)
file(GENERATE OUTPUT ${CODEC_WORKER_CONFIG} CONTENT "${CODEC_WORKERS_ENABLED}\n")
# libwebrtc's screen capture talks to xdg-desktop-portal with GDBus.
pkg_check_modules(GIO REQUIRED IMPORTED_TARGET gio-2.0)
find_program(CARGO cargo REQUIRED)
find_program(CBINDGEN cbindgen REQUIRED)

set(CARGO_TARGET_DIR ${CMAKE_BINARY_DIR}/cargo)
set(FFI_LIB ${CARGO_TARGET_DIR}/release/libteams_redir_ffi.a)
set(FFI_HEADER ${CMAKE_BINARY_DIR}/include/tr_core.h)
# The vendored LiveKit crates count too: a change to their C++ must rebuild the add-in.
file(GLOB_RECURSE RUST_SOURCES CONFIGURE_DEPENDS ${CMAKE_SOURCE_DIR}/crates/*.rs ${CMAKE_SOURCE_DIR}/crates/*/Cargo.toml
  ${CMAKE_SOURCE_DIR}/vendor/*.rs ${CMAKE_SOURCE_DIR}/vendor/*.cpp ${CMAKE_SOURCE_DIR}/vendor/*.h)

# The Rust core, as a static library.
add_custom_command(
  OUTPUT ${FFI_LIB}
  COMMAND ${CMAKE_COMMAND} -E env CARGO_TARGET_DIR=${CARGO_TARGET_DIR}
          TEAMS_REDIR_CODEC_WORKERS=${CODEC_WORKERS_ENABLED}
          ${CARGO} build --release --locked -p teams-redir-ffi
  WORKING_DIRECTORY ${CMAKE_SOURCE_DIR}
  DEPENDS ${RUST_SOURCES} ${CMAKE_SOURCE_DIR}/Cargo.toml ${CMAKE_SOURCE_DIR}/Cargo.lock ${CODEC_WORKER_CONFIG}
  COMMENT "cargo build teams-redir-ffi")

# The C header for it.
add_custom_command(
  OUTPUT ${FFI_HEADER}
  COMMAND ${CMAKE_COMMAND} -E make_directory ${CMAKE_BINARY_DIR}/include
  COMMAND ${CBINDGEN} --config ${CMAKE_SOURCE_DIR}/crates/ffi/cbindgen.toml
          --crate teams-redir-ffi --output ${FFI_HEADER} ${CMAKE_SOURCE_DIR}/crates/ffi
  DEPENDS ${RUST_SOURCES} ${CMAKE_SOURCE_DIR}/crates/ffi/cbindgen.toml
  COMMENT "cbindgen tr_core.h")
add_custom_target(teams_redir_rust DEPENDS ${FFI_LIB} ${FFI_HEADER})

# The helper that shows the call's video in windows. Optional: without SDL3 there is no video
# window, and audio calls are unaffected.
pkg_check_modules(SDL3 QUIET sdl3)
if(SDL3_FOUND)
  set(VIDEO_BIN ${CARGO_TARGET_DIR}/release/teams-redir-video)
  add_custom_command(
    OUTPUT ${VIDEO_BIN}
    COMMAND ${CMAKE_COMMAND} -E env CARGO_TARGET_DIR=${CARGO_TARGET_DIR}
            TEAMS_REDIR_CODEC_WORKERS=${CODEC_WORKERS_ENABLED}
            ${CARGO} build --release --locked -p teams-redir-video-window
    WORKING_DIRECTORY ${CMAKE_SOURCE_DIR}
    DEPENDS ${RUST_SOURCES} ${CMAKE_SOURCE_DIR}/Cargo.toml ${CMAKE_SOURCE_DIR}/Cargo.lock ${CODEC_WORKER_CONFIG}
    COMMENT "cargo build teams-redir-video")
  add_custom_target(teams_redir_video ALL DEPENDS ${VIDEO_BIN})
  install(PROGRAMS ${VIDEO_BIN} DESTINATION lib/freerdp3)
else()
  message(WARNING "SDL3 not found: teams-redir-video (the video windows) will not be built")
endif()

# FreeRDP loads /dvc:teams-redir from lib<name>-client.so and calls DVCPluginEntry.
add_library(teams-redir-client MODULE shim/shim.c)
if(HAVE_FREERDP_WTS_SERVICES)
  target_compile_definitions(teams-redir-client PRIVATE HAVE_FREERDP_WTS_SERVICES)
  target_sources(teams-redir-client PRIVATE shim/video.c)
  target_link_libraries(teams-redir-client PRIVATE PkgConfig::SWSCALE)
endif()
add_dependencies(teams-redir-client teams_redir_rust)
target_include_directories(teams-redir-client PRIVATE ${CMAKE_BINARY_DIR}/include)
target_compile_options(teams-redir-client PRIVATE -Wall -Wextra -fvisibility=hidden)
target_link_libraries(teams-redir-client PRIVATE PkgConfig::FREERDP
  ${FFI_LIB}
  PkgConfig::GIO Threads::Threads ${CMAKE_DL_LIBS} m)
# Export only the entry point: libwebrtc (phase 1.5) brings its own BoringSSL and abseil, and
# FreeRDP has OpenSSL in the same process.
target_link_options(teams-redir-client PRIVATE
  -Wl,--version-script=${CMAKE_SOURCE_DIR}/shim/teams-redir.map -Wl,--exclude-libs,ALL -Wl,--gc-sections)
set_target_properties(teams-redir-client PROPERTIES PREFIX "lib" C_STANDARD 11)

install(TARGETS teams-redir-client LIBRARY DESTINATION lib/freerdp3)

# Drives the built module through FreeRDP's DVC plugin interface with a mock channel manager.
enable_testing()
add_executable(shim_test tests/shim_test.c)
if(HAVE_FREERDP_WTS_SERVICES)
  target_compile_definitions(shim_test PRIVATE HAVE_FREERDP_WTS_SERVICES)
  target_sources(shim_test PRIVATE shim/video.c)
  target_link_libraries(shim_test PRIVATE PkgConfig::SWSCALE)
  target_include_directories(shim_test PRIVATE ${CMAKE_BINARY_DIR}/include)
  add_test(NAME video_bridge COMMAND shim_test --video-only)
  add_test(NAME shim_embedded COMMAND ${CMAKE_COMMAND} -E env TEAMS_REDIR_STATE_DIR=${CMAKE_BINARY_DIR}/test-state
           TEAMS_REDIR_TRANSCRIPTS=off $<TARGET_FILE:shim_test> $<TARGET_FILE:teams-redir-client> --embedded)
endif()
target_link_libraries(shim_test PRIVATE PkgConfig::FREERDP ${CMAKE_DL_LIBS})
add_dependencies(shim_test teams-redir-client)
add_test(NAME shim COMMAND ${CMAKE_COMMAND} -E env TEAMS_REDIR_STATE_DIR=${CMAKE_BINARY_DIR}/test-state
         TEAMS_REDIR_TRANSCRIPTS=off $<TARGET_FILE:shim_test> $<TARGET_FILE:teams-redir-client>)

# This test binary itself uses only the pre-service ABI, so it also runs on older FreeRDP.
add_executable(shim_legacy_test tests/shim_test.c)
target_link_libraries(shim_legacy_test PRIVATE PkgConfig::FREERDP ${CMAKE_DL_LIBS})
add_dependencies(shim_legacy_test teams-redir-client)
add_test(NAME shim_legacy COMMAND ${CMAKE_COMMAND} -E env
         TEAMS_REDIR_STATE_DIR=${CMAKE_BINARY_DIR}/legacy-test-state TEAMS_REDIR_TRANSCRIPTS=off
         $<TARGET_FILE:shim_legacy_test> $<TARGET_FILE:teams-redir-client>)
