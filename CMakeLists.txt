cmake_minimum_required(VERSION 3.21)
project(findit LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_AUTOMOC ON)
set(CMAKE_AUTORCC ON)
if(NOT CMAKE_BUILD_TYPE)
  set(CMAKE_BUILD_TYPE Release)
endif()

find_package(Qt6 REQUIRED COMPONENTS Core Gui Network Qml Quick QuickControls2 DBus Concurrent Test)
find_package(PkgConfig REQUIRED)
pkg_check_modules(POPPLER_QT6 REQUIRED IMPORTED_TARGET poppler-qt6)
find_package(LayerShellQt REQUIRED)
find_program(CARGO cargo REQUIRED)

# Everything but main.cpp, shared by the app and later tests.
file(GLOB findit_sources CONFIGURE_DEPENDS src/*.cpp src/*.h)
list(REMOVE_ITEM findit_sources ${CMAKE_SOURCE_DIR}/src/main.cpp)
add_library(findit_core STATIC ${findit_sources})
target_include_directories(findit_core PUBLIC src include)
target_compile_options(findit_core PUBLIC -Wall -Wextra)

set(FINDIT_CARGO_TARGET_DIR "${CMAKE_BINARY_DIR}/cargo")
set(FINDIT_RUST_LIB "${FINDIT_CARGO_TARGET_DIR}/release/libfindit.a")
set(FINDIT_CLI "${FINDIT_CARGO_TARGET_DIR}/release/findit-cli")

add_custom_target(findit_rust
  COMMAND ${CMAKE_COMMAND} -E env "CARGO_TARGET_DIR=${FINDIT_CARGO_TARGET_DIR}"
          ${CARGO} build --release -p findit-ffi -p findit-bins
  WORKING_DIRECTORY ${CMAKE_SOURCE_DIR}
  BYPRODUCTS ${FINDIT_RUST_LIB} ${FINDIT_CLI}
  COMMENT "Building findit Rust staticlib and CLI"
  VERBATIM
  USES_TERMINAL
)

add_library(findit_ffi STATIC IMPORTED GLOBAL)
set_target_properties(findit_ffi PROPERTIES IMPORTED_LOCATION "${FINDIT_RUST_LIB}")
add_dependencies(findit_ffi findit_rust)

# Native libs from `cargo rustc -p findit-ffi --release -- --print native-static-libs`
# (libgcc_s, libutil, librt, libpthread, libm, libdl; libc is supplied by the driver).
target_link_libraries(findit_core PUBLIC
  Qt6::Core
  Qt6::Gui
  Qt6::Network
  Qt6::Qml
  Qt6::Quick
  Qt6::QuickControls2
  Qt6::DBus
  Qt6::Concurrent
  PkgConfig::POPPLER_QT6
  LayerShellQt::Interface
  findit_ffi
  gcc_s
  util
  rt
  pthread
  m
  dl
)
add_dependencies(findit_core findit_rust)

add_executable(findit src/main.cpp src/resources.qrc)
target_link_libraries(findit PRIVATE findit_core)
add_dependencies(findit findit_rust)
add_custom_command(TARGET findit POST_BUILD
  COMMAND ${CMAKE_COMMAND} -E copy_if_different "${FINDIT_CLI}" "$<TARGET_FILE_DIR:findit>/findit-cli"
  VERBATIM
)

enable_testing()
foreach(test_name IN ITEMS backend_tests theme_translator_tests ui_tests)
  add_executable(${test_name} tests/${test_name}.cpp src/resources.qrc)
  target_link_libraries(${test_name} PRIVATE findit_core Qt6::Test)
  add_test(NAME ${test_name} COMMAND ${test_name})
  set_tests_properties(${test_name} PROPERTIES
    ENVIRONMENT "QT_QPA_PLATFORM=offscreen;QT_FORCE_STDERR_LOGGING=1"
    WORKING_DIRECTORY "${CMAKE_SOURCE_DIR}")
endforeach()

include(GNUInstallDirs)
install(TARGETS findit RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR})
install(PROGRAMS ${FINDIT_CLI} DESTINATION ${CMAKE_INSTALL_LIBDIR}/findit BUILD_DEPENDS findit_rust)
install(FILES share/findit.desktop DESTINATION ${CMAKE_INSTALL_DATADIR}/applications)
install(FILES share/findit.svg DESTINATION ${CMAKE_INSTALL_DATADIR}/icons/hicolor/scalable/apps)
install(FILES share/findit.service DESTINATION ${CMAKE_INSTALL_LIBDIR}/systemd/user)
install(FILES share/hyprland-example.lua DESTINATION ${CMAKE_INSTALL_DATADIR}/doc/findit)
install(FILES LICENSE DESTINATION ${CMAKE_INSTALL_DATADIR}/licenses/findit)
