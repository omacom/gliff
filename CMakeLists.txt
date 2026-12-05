cmake_minimum_required(VERSION 3.21)
project(gliff LANGUAGES CXX C)
find_package(Qt6 REQUIRED COMPONENTS Core Network)
find_package(PkgConfig REQUIRED)
pkg_check_modules(XKBCOMMON REQUIRED IMPORTED_TARGET xkbcommon)
pkg_check_modules(WAYLANDCLIENT REQUIRED IMPORTED_TARGET wayland-client)
pkg_check_modules(OPENH264 REQUIRED IMPORTED_TARGET openh264)
find_program(WAYLAND_SCANNER wayland-scanner REQUIRED)
set(CMAKE_AUTOMOC ON)

set(GLIFF_GENERATED_PROTOCOLS "${CMAKE_CURRENT_BINARY_DIR}/protocols")
file(MAKE_DIRECTORY "${GLIFF_GENERATED_PROTOCOLS}")
set(GLIFF_PROTOCOL_SOURCES)
foreach(protocol IN ITEMS
    "${CMAKE_CURRENT_SOURCE_DIR}/protocols/virtual-keyboard-unstable-v1.xml"
    "${CMAKE_CURRENT_SOURCE_DIR}/protocols/wlr-virtual-pointer-unstable-v1.xml"
    "${CMAKE_CURRENT_SOURCE_DIR}/protocols/ext-foreign-toplevel-list-v1.xml"
    "${CMAKE_CURRENT_SOURCE_DIR}/protocols/ext-image-capture-source-v1.xml"
    "${CMAKE_CURRENT_SOURCE_DIR}/protocols/ext-image-copy-capture-v1.xml")
  get_filename_component(protocol_name "${protocol}" NAME_WE)
  set(protocol_header "${GLIFF_GENERATED_PROTOCOLS}/${protocol_name}-client-protocol.h")
  set(protocol_code "${GLIFF_GENERATED_PROTOCOLS}/${protocol_name}-protocol.c")
  add_custom_command(
    OUTPUT "${protocol_header}" "${protocol_code}"
    COMMAND "${WAYLAND_SCANNER}" client-header "${protocol}" "${protocol_header}"
    COMMAND "${WAYLAND_SCANNER}" private-code "${protocol}" "${protocol_code}"
    DEPENDS "${protocol}"
    VERBATIM)
  list(APPEND GLIFF_PROTOCOL_SOURCES "${protocol_header}" "${protocol_code}")
endforeach()

add_library(gliff-proto STATIC
  src/captureworker.cpp
  src/captureworker.h
  src/clientinput.cpp
  src/clientinput.h
  src/chroma.cpp
  src/chroma.h
  src/color.cpp
  src/color.h
  src/frame.cpp
  src/frame.h
  src/framedconnection.cpp
  src/framedconnection.h
  src/hypripc.cpp
  src/hypripc.h
  src/keymap.cpp
  src/keymap.h
  src/keymapwatcher.cpp
  src/keymapwatcher.h
  src/message.cpp
  src/message.h
  src/outputcapture.cpp
  src/outputcapture.h
  src/serverhandshake.cpp
  src/serverhandshake.h
  src/softwareencoder.cpp
  src/softwareencoder.h
  src/serversession.cpp
  src/serversession.h
  src/stdioiodevice.cpp
  src/stdioiodevice.h
  src/sshprocess.cpp
  src/sshprocess.h
  src/virtualkeyboard.cpp
  src/virtualkeyboard.h
  src/virtualpointer.cpp
  src/virtualpointer.h
  ${GLIFF_PROTOCOL_SOURCES}
)
target_compile_features(gliff-proto PUBLIC cxx_std_20)
target_include_directories(gliff-proto PUBLIC "${CMAKE_CURRENT_SOURCE_DIR}/src"
  PRIVATE "${GLIFF_GENERATED_PROTOCOLS}")
target_link_libraries(gliff-proto PUBLIC Qt6::Core Qt6::Network PkgConfig::XKBCOMMON PkgConfig::WAYLANDCLIENT PkgConfig::OPENH264)
target_compile_options(gliff-proto PRIVATE -Wall -Wextra -Wpedantic -Werror)

add_executable(gliff-server src/servermain.cpp)
target_compile_features(gliff-server PRIVATE cxx_std_20)
target_link_libraries(gliff-server PRIVATE gliff-proto Qt6::Core)
target_compile_options(gliff-server PRIVATE -Wall -Wextra -Wpedantic -Werror)

install(TARGETS gliff-proto ARCHIVE DESTINATION lib)
install(TARGETS gliff-server RUNTIME DESTINATION bin)
install(FILES src/captureworker.h src/clientinput.h src/chroma.h src/color.h src/frame.h src/framedconnection.h src/hypripc.h src/keymap.h src/keymapwatcher.h src/message.h src/outputcapture.h src/serverhandshake.h src/serversession.h src/softwareencoder.h src/stdioiodevice.h src/sshprocess.h src/virtualkeyboard.h src/virtualpointer.h DESTINATION include/gliff)

option(GLIFF_BUILD_TESTS "Build Gliff unit tests" ON)
if(GLIFF_BUILD_TESTS)
  find_package(Qt6 QUIET COMPONENTS Test)
  if(Qt6Test_FOUND)
    enable_testing()
    add_executable(framedconnectiontest tests/framedconnectiontest.cpp)
    target_compile_features(framedconnectiontest PRIVATE cxx_std_20)
    target_link_libraries(framedconnectiontest PRIVATE gliff-proto Qt6::Test)
    target_compile_options(framedconnectiontest PRIVATE -Wall -Wextra -Wpedantic -Werror)
    add_test(NAME framedconnection COMMAND framedconnectiontest)
  else()
    message(STATUS "Qt6::Test not found; building Gliff without unit tests")
  endif()
endif()
