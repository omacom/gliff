# Gliff

Remote desktop for Hyprland over SSH, with GPU H.264 encoding and 4:4:4
chroma so remote sessions stay sharp.

This is the native C++/Qt implementation. It captures Hyprland outputs
through the image capture source and copy capture Wayland protocols,
encodes frames with openh264, streams them over an SSH transport, and
handles remote input and virtual pointer or keyboard devices. A headless
stdio server executable lets another machine drive the session without a
display server on the serving side.

## Build

    cmake -S . -B build -DCMAKE_BUILD_TYPE=Release
    cmake --build build

Dependencies: Qt6 (Core, Network), wayland-client, libxkbcommon,
openh264, wayland-scanner.
