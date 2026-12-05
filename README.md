# Gliff

Remote desktop for Hyprland over SSH, with software H.264 encoding and
4:4:4 chroma so remote sessions stay sharp.

This is the native C++/Qt implementation. It captures Hyprland outputs
through the image capture source and copy capture Wayland protocols,
encodes frames with openh264, streams them over an SSH transport, and
handles remote input and virtual pointer or keyboard devices. The server
must run inside an existing Hyprland session: "headless" means it drives
a dedicated virtual output created in that session, not a machine
without a display server. On a slow link the server drops encoded frames
and resynchronizes with a keyframe instead of queueing without bound.

## Build

    cmake -S . -B build -DCMAKE_BUILD_TYPE=Release
    cmake --build build
    ctest --test-dir build --output-on-failure

Dependencies: Qt6 (Core, Network, Test), wayland-client, libxkbcommon,
openh264, wayland-scanner.
