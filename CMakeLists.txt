cmake_minimum_required(VERSION 3.21)
project(gliff LANGUAGES C CXX)

find_package(Qt6 REQUIRED COMPONENTS Core Gui Network Qml Quick QuickControls2)
option(GLIFF_BUILD_TESTS "Build Gliff clipboard tests" OFF)
find_package(PkgConfig REQUIRED)
pkg_check_modules(XKBCOMMON REQUIRED IMPORTED_TARGET xkbcommon)
pkg_check_modules(WAYLANDCLIENT REQUIRED IMPORTED_TARGET wayland-client)
pkg_check_modules(OPENH264 REQUIRED IMPORTED_TARGET openh264)
pkg_check_modules(AVCODEC REQUIRED IMPORTED_TARGET libavcodec libavutil)
find_program(WAYLAND_SCANNER wayland-scanner REQUIRED)
set(CMAKE_AUTOMOC ON)
qt_policy(SET QTP0001 NEW)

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
  src/clientconnection.cpp
  src/clientconnection.h
  src/clipboardfiles.cpp
  src/clipboardfiles.h
  src/clipboardtransfers.cpp
  src/clipboardtransfers.h
  src/chroma.cpp
  src/chroma.h
  src/color.cpp
  src/color.h
  src/frame.cpp
  src/frame.h
  src/hardwareencoder.cpp
  src/hardwareencoder.h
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
  src/softwaredecoder.cpp
  src/softwaredecoder.h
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
target_link_libraries(gliff-proto PUBLIC Qt6::Core Qt6::Network PkgConfig::XKBCOMMON PkgConfig::WAYLANDCLIENT PkgConfig::OPENH264 PkgConfig::AVCODEC)
target_compile_options(gliff-proto PRIVATE -Wall -Wextra -Wpedantic -Werror)

add_executable(gliff-server src/servermain.cpp)
target_compile_features(gliff-server PRIVATE cxx_std_20)
target_link_libraries(gliff-server PRIVATE gliff-proto Qt6::Core Qt6::Gui)
target_compile_options(gliff-server PRIVATE -Wall -Wextra -Wpedantic -Werror)

qt_add_executable(gliff
  src/clientmain.cpp
  src/glifftheme.cpp
  src/glifftheme.h
  src/gliffcontroller.cpp
  src/gliffcontroller.h
  src/frameview.cpp
  src/frameview.h
)
qt_add_qml_module(gliff
  URI Omarchy.Gliff
  VERSION 1.0
  QML_FILES Main.qml
)
target_compile_features(gliff PRIVATE cxx_std_20)
target_link_libraries(gliff PRIVATE gliff-proto Qt6::Core Qt6::Gui Qt6::Qml Qt6::Quick Qt6::QuickControls2)
target_compile_options(gliff PRIVATE -Wall -Wextra -Wpedantic -Werror)

if(GLIFF_BUILD_TESTS)
  find_package(Qt6 REQUIRED COMPONENTS Test)
  enable_testing()
  qt_add_executable(gliff-clipboard-tests tests/test_clipboard.cpp)
  target_link_libraries(gliff-clipboard-tests PRIVATE gliff-proto Qt6::Test)
  target_compile_features(gliff-clipboard-tests PRIVATE cxx_std_20)
  target_compile_options(gliff-clipboard-tests PRIVATE -Wall -Wextra -Wpedantic -Werror)
  add_test(NAME gliff-clipboard COMMAND gliff-clipboard-tests)

  qt_add_executable(gliff-framedconnection-tests tests/framedconnectiontest.cpp)
  target_link_libraries(gliff-framedconnection-tests PRIVATE gliff-proto Qt6::Test)
  target_compile_features(gliff-framedconnection-tests PRIVATE cxx_std_20)
  target_compile_options(gliff-framedconnection-tests PRIVATE -Wall -Wextra -Wpedantic -Werror)
  add_test(NAME gliff-framedconnection COMMAND gliff-framedconnection-tests)

  qt_add_executable(gliff-protocol-tests tests/test_protocol.cpp)
  target_link_libraries(gliff-protocol-tests PRIVATE gliff-proto Qt6::Test)
  target_compile_features(gliff-protocol-tests PRIVATE cxx_std_20)
  target_compile_options(gliff-protocol-tests PRIVATE -Wall -Wextra -Wpedantic -Werror)
  add_test(NAME gliff-protocol COMMAND gliff-protocol-tests)

  qt_add_executable(gliff-server-shutdown-tests tests/test_server_shutdown.cpp)
  target_link_libraries(gliff-server-shutdown-tests PRIVATE Qt6::Core Qt6::Test)
  target_compile_features(gliff-server-shutdown-tests PRIVATE cxx_std_20)
  target_compile_options(gliff-server-shutdown-tests PRIVATE -Wall -Wextra -Wpedantic -Werror)
  add_test(NAME gliff-server-shutdown
    COMMAND gliff-server-shutdown-tests $<TARGET_FILE:gliff-server>)
endif()

include(GNUInstallDirs)
install(TARGETS gliff-proto ARCHIVE DESTINATION ${CMAKE_INSTALL_LIBDIR})
install(TARGETS gliff gliff-server RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR})
install(FILES share/gliff.desktop DESTINATION ${CMAKE_INSTALL_DATADIR}/applications)
install(FILES share/gliff.svg DESTINATION ${CMAKE_INSTALL_DATADIR}/icons/hicolor/scalable/apps)
install(FILES LICENSE NOTICE DESTINATION ${CMAKE_INSTALL_DATADIR}/licenses/gliff)
install(FILES src/captureworker.h src/clientconnection.h src/clientinput.h src/clipboardfiles.h src/clipboardtransfers.h src/chroma.h src/color.h src/frame.h src/framedconnection.h src/hardwareencoder.h src/hypripc.h src/keymap.h src/keymapwatcher.h src/message.h src/outputcapture.h src/serverhandshake.h src/serversession.h src/softwareencoder.h src/softwaredecoder.h src/stdioiodevice.h src/sshprocess.h src/virtualkeyboard.h src/virtualpointer.h DESTINATION ${CMAKE_INSTALL_INCLUDEDIR}/gliff)
