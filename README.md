# Gliff

Remote desktop for Hyprland over SSH, with software H.264 encoding and
4:4:4 chroma so remote sessions stay sharp.

This is the native C++/Qt implementation. It captures Hyprland outputs
through the image capture source and copy capture Wayland protocols,
encodes frames with openh264, streams them over an SSH transport, and
handles remote input and virtual pointer or keyboard devices. The Qt Quick
client can mirror a named remote output or create a private "headless"
screen that follows the window size. The server must run inside an existing
Hyprland session: "headless" means it drives a dedicated virtual output
created in that session, not a machine without a display server. On a slow
link the server drops encoded frames and resynchronizes with a keyframe
instead of queueing without bound.

Both executables are built from this tree: `gliff` is the Qt Quick client
and `gliff-server` is the stdio streaming server that the client starts over
SSH.

## Build

    cmake -S . -B build -DCMAKE_BUILD_TYPE=Release
    cmake --build build
    ctest --test-dir build --output-on-failure

To build the clipboard tests, configure with `-DGLIFF_BUILD_TESTS=ON`.

Dependencies: Qt6 (Core, Gui, Network, Qml, Quick, QuickControls2, and Test
for the tests), wayland-client, libxkbcommon, openh264, libavcodec/libavutil,
and wayland-scanner.

## Usage

    gliff user@host
    gliff --headless user@host
    gliff --output DP-1 user@host

Run `gliff-server` on the remote machine. If it is installed in a non-standard
location, pass `--server-bin`.
