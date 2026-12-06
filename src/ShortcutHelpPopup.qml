import QtQuick
import QtQuick.Controls
import QtQuick.Controls.Material
import QtQuick.Layouts

Popup {
    id: shortcutHelp
    objectName: "shortcutHelp"
    anchors.centerIn: Overlay.overlay
    modal: true
    focus: true
    padding: 16
    width: 520
    // Hug the shortcut rows with no blank space below the last one.
    height: Math.min(Overlay.overlay.height - 40, contentItem.implicitHeight + topPadding + bottomPadding)
    closePolicy: Popup.CloseOnEscape | Popup.CloseOnPressOutside

    Material.theme: theme.light ? Material.Light : Material.Dark
    Material.accent: theme.accent
    Material.background: theme.background
    Material.foreground: theme.foreground
    Material.roundedScale: theme.radius
    font.pixelSize: theme.textSize

    background: Rectangle {
        color: theme.background
        border.color: theme.colors.selection
        border.width: 1
        radius: theme.radius
    }

    // Keys stay as written. Actions are the English catalog strings.
    readonly property var entries: [
        {
            key: "Down / Ctrl+N",
            action: qsTr("Next result")
        },
        {
            key: "Up / Ctrl+P",
            action: qsTr("Previous result")
        },
        {
            key: "Return",
            action: qsTr("Open the selected file")
        },
        {
            key: "Ctrl+Return",
            action: qsTr("Open in the editor")
        },
        {
            key: "Ctrl+Shift+Return",
            action: qsTr("Reveal in the file manager")
        },
        {
            key: "Ctrl+C",
            action: qsTr("Copy the path")
        },
        {
            key: "Ctrl+E",
            action: qsTr("Edit the preview")
        },
        {
            key: "Ctrl+S",
            action: qsTr("Save the preview")
        },
        {
            key: "Ctrl+G",
            action: qsTr("Next content match")
        },
        {
            key: "Ctrl+Shift+G",
            action: qsTr("Previous content match")
        },
        {
            key: "Ctrl+I",
            action: qsTr("Why this file ranked here")
        },
        {
            key: "Ctrl+Backspace",
            action: qsTr("Move the file to Trash")
        },
        {
            key: "Ctrl+Z",
            action: qsTr("Undo the last Trash")
        },
        {
            key: "Ctrl+L",
            action: qsTr("Focus the search field")
        },
        {
            key: "Ctrl+,",
            action: qsTr("Open Settings")
        },
        {
            key: "F1 / Ctrl+?",
            action: qsTr("Show or hide the shortcuts")
        },
        {
            key: "Escape",
            action: qsTr("Clear the query, hide, or quit")
        },
        {
            key: "Ctrl+Q",
            action: qsTr("Quit Findit")
        }
    ]

    // An Item holds the implicit width. A ColumnLayout overwrites its own.
    contentItem: Item {
        implicitWidth: 480
        implicitHeight: body.implicitHeight
        LayoutMirroring.enabled: Qt.application.layoutDirection === Qt.RightToLeft
        LayoutMirroring.childrenInherit: true

        ColumnLayout {
            id: body
            width: parent.width
            spacing: 8

            Label {
                text: qsTr("Keyboard shortcuts")
                font.bold: true
                font.pixelSize: theme.textSize + 6
                color: theme.foreground
                wrapMode: Text.Wrap
                Layout.fillWidth: true
            }

            Flickable {
                Layout.fillWidth: true
                // The rows are created before the popup joins the overlay, when
                // Overlay.overlay is still null.
                Layout.preferredHeight: Math.min(host.implicitHeight, (Overlay.overlay ? Overlay.overlay.height : 640) - 140)
                contentWidth: width
                contentHeight: host.implicitHeight
                clip: true
                flickableDirection: Flickable.VerticalFlick
                boundsBehavior: Flickable.StopAtBounds

                ScrollBar.vertical: ScrollBar {
                    policy: ScrollBar.AsNeeded
                    Material.roundedScale: theme.radius
                }

                Item {
                    id: host
                    width: parent.width
                    height: rows.implicitHeight
                    implicitHeight: rows.implicitHeight

                    ColumnLayout {
                        id: rows
                        width: parent.width
                        spacing: 6

                        Repeater {
                            model: shortcutHelp.entries
                            delegate: RowLayout {
                                required property var modelData
                                Layout.fillWidth: true
                                spacing: 12

                                Label {
                                    text: modelData.key
                                    font.bold: true
                                    color: theme.accent
                                    font.pixelSize: theme.textSize
                                    Layout.alignment: Qt.AlignTop
                                }

                                Label {
                                    text: modelData.action
                                    color: theme.foreground
                                    wrapMode: Text.Wrap
                                    font.pixelSize: theme.textSize
                                    Layout.fillWidth: true
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
