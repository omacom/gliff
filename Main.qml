import QtQuick
import QtQuick.Controls
import QtQuick.Controls.Material
import QtQuick.Layouts
import Omarchy.Gliff

ApplicationWindow {
    id: window
    width: 1120
    height: 720
    minimumWidth: 520
    minimumHeight: 360
    visible: true
    title: "Gliff"
    Material.theme: theme.light ? Material.Light : Material.Dark
    Material.background: theme.colors.background
    Material.foreground: theme.colors.foreground
    Material.accent: theme.colors.accent
    color: theme.colors.background

    property bool headless: initialHeadless
    property string outputName: initialOutput
    property string serverBinary: initialServerBinary
    property var serverArguments: initialServerArguments

    function connectRemote() {
        gliff.connectToHost(hostField.text, headless, outputName,
                            serverBinary, serverArguments)
    }

    header: ToolBar {
        Material.background: theme.colors.background
        RowLayout {
            anchors.fill: parent
            anchors.leftMargin: 12
            anchors.rightMargin: 12
            spacing: 8

            Label {
                text: "Gliff"
                font.bold: true
            }

            ComboBox {
                id: recentHosts
                Layout.preferredWidth: 190
                model: gliff.recentHosts
                visible: count > 0
                onActivated: hostField.text = currentText
                displayText: currentIndex < 0 ? "Recent hosts" : currentText
            }

            TextField {
                id: hostField
                Layout.fillWidth: true
                text: initialHost
                placeholderText: "user@host"
                selectByMouse: true
                onAccepted: window.connectRemote()
            }

            CheckBox {
                text: "Private screen"
                checked: window.headless
                onToggled: window.headless = checked
            }

            Button {
                text: "Connect"
                onClicked: window.connectRemote()
            }

            Button {
                text: "Disconnect"
                onClicked: gliff.disconnectFromHost()
            }
        }
    }

    ColumnLayout {
        anchors.fill: parent
        spacing: 0

        Item {
            id: canvas
            Layout.fillWidth: true
            Layout.fillHeight: true
            focus: true
            clip: true

            FrameView {
                id: remoteFrame
                anchors.fill: parent
                frame: gliff.frame
                cursorImage: gliff.cursorImage
                cursorHotspot: gliff.cursorHotspot
                cursorPosition: gliff.cursorPosition
                cursorVisible: gliff.cursorVisible
            }

            MouseArea {
                id: remoteInput
                anchors.fill: parent
                hoverEnabled: true
                acceptedButtons: Qt.LeftButton | Qt.RightButton | Qt.MiddleButton
                cursorShape: Qt.BlankCursor
                onEntered: canvas.forceActiveFocus()
                onPositionChanged: function(mouse) {
                    const fw = gliff.frameWidth || 1
                    const fh = gliff.frameHeight || 1
                    const scale = Math.min(width / fw, height / fh)
                    const shownWidth = fw * scale
                    const shownHeight = fh * scale
                    const left = (width - shownWidth) / 2
                    const top = (height - shownHeight) / 2
                    const x = Math.max(0, Math.min(fw - 1, (mouse.x - left) / scale))
                    const y = Math.max(0, Math.min(fh - 1, (mouse.y - top) / scale))
                    gliff.movePointer(x, y)
                }
                onPressed: function(mouse) {
                    canvas.forceActiveFocus()
                    gliff.sendPointerButton(buttonCode(mouse.button), true)
                }
                onReleased: function(mouse) {
                    gliff.sendPointerButton(buttonCode(mouse.button), false)
                }
                onWheel: function(wheel) {
                    const axis = Math.abs(wheel.angleDelta.y) >= Math.abs(wheel.angleDelta.x) ? 0 : 1
                    const delta = axis === 0 ? wheel.angleDelta.y : wheel.angleDelta.x
                    gliff.sendPointerAxis(axis, delta / 120 * 15)
                }
                function buttonCode(button) {
                    if (button === Qt.LeftButton) return 272
                    if (button === Qt.RightButton) return 273
                    if (button === Qt.MiddleButton) return 274
                    return 0
                }
            }

            Timer {
                id: resizeTimer
                interval: 250
                repeat: false
                onTriggered: {
                    const targetWidth = Math.max(320, Math.min(4096, Math.round(canvas.width)))
                    const targetHeight = Math.max(240, Math.min(4096, Math.round(canvas.height)))
                    gliff.resizeRemote(targetWidth, targetHeight)
                }
            }

            onWidthChanged: resizeTimer.restart()
            onHeightChanged: resizeTimer.restart()
            Connections {
                target: gliff
                function onStatusChanged() {
                    if (gliff.status === "Receiving video") resizeTimer.restart()
                }
            }

            Keys.onPressed: function(event) {
                if (event.isAutoRepeat || event.nativeScanCode <= 8) return
                gliff.sendKey(event.nativeScanCode - 8, true)
                event.accepted = true
            }
            Keys.onReleased: function(event) {
                if (event.isAutoRepeat || event.nativeScanCode <= 8) return
                gliff.sendKey(event.nativeScanCode - 8, false)
                event.accepted = true
            }
        }

        Rectangle {
            Layout.fillWidth: true
            height: 32
            color: theme.colors.background
            Label {
                anchors.fill: parent
                anchors.leftMargin: 12
                verticalAlignment: Text.AlignVCenter
                text: gliff.status + (gliff.frameWidth > 0 ? "  ·  " + gliff.frameWidth + " × " + gliff.frameHeight : "")
                elide: Text.ElideRight
            }
        }
    }

}
