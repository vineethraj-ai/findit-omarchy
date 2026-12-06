import QtQuick
import QtQuick.Controls
import QtQuick.Controls.Material
import QtQuick.Layouts

Dialog {
    id: settingsDialog
    objectName: "settingsDialog"
    anchors.centerIn: Overlay.overlay
    modal: true
    focus: true
    title: qsTr("Settings")
    padding: 16
    spacing: 8
    // Stay inside the window. The list scrolls instead of drawing past the edge.
    width: 560
    height: Math.min(Overlay.overlay.height - 40, 600)
    closePolicy: Popup.CloseOnEscape

    Material.theme: theme.light ? Material.Light : Material.Dark
    Material.accent: theme.accent
    Material.background: theme.background
    Material.foreground: theme.foreground
    Material.roundedScale: theme.radius
    font.pixelSize: theme.textSize

    // Material's dialog background leaves the content see-through on a custom
    // window color. Draw one that follows the Omarchy palette.
    background: Rectangle {
        color: theme.background
        border.color: theme.colors.selection
        border.width: 1
        radius: theme.radius
    }

    header: Label {
        text: settingsDialog.title
        font.bold: true
        font.pixelSize: theme.textSize + 6
        color: theme.foreground
        elide: Text.ElideRight
        leftPadding: 16
        rightPadding: 16
        topPadding: 16
        bottomPadding: 8
        LayoutMirroring.enabled: Qt.application.layoutDirection === Qt.RightToLeft
        LayoutMirroring.childrenInherit: true
    }

    // The header sits outside Dialog.padding, so it carries its own. The footer
    // gives the list a visible end and a way out that is not the Escape key.
    footer: Item {
        implicitHeight: closeRow.implicitHeight + 32
        LayoutMirroring.enabled: Qt.application.layoutDirection === Qt.RightToLeft
        LayoutMirroring.childrenInherit: true

        RowLayout {
            id: closeRow
            anchors.fill: parent
            anchors.margins: 16
            spacing: 8

            Item {
                Layout.fillWidth: true
            }

            Button {
                text: qsTr("Close")
                font.pixelSize: theme.textSize
                Material.roundedScale: theme.radius
                onClicked: settingsDialog.close()
            }
        }
    }

    // SettingsStore saves each change. applySettings reloads the engine.
    onClosed: backend.applySettings()
    onOpened: {
        excludeNamesField.refresh();
    }

    // One name per line. TextArea, not TextField: a TextField hides every line
    // after the first and commits on Return. Text is not bound, so a commit
    // cannot loop back into the field.
    component ExcludeListField: TextArea {
        id: field
        property var entries: []
        property bool writing: false

        wrapMode: TextEdit.Wrap
        textFormat: TextEdit.PlainText
        selectByMouse: true
        Material.roundedScale: theme.radius
        font.pixelSize: theme.textSize
        color: theme.foreground
        padding: 8

        function joined(list) {
            return list ? list.join("\n") : "";
        }

        function commit() {
            const parts = text.split("\n");
            const kept = [];
            for (let i = 0; i < parts.length; ++i) {
                let line = parts[i];
                if (line.endsWith("\r"))
                    line = line.slice(0, -1);
                if (line.length > 0)
                    kept.push(line);
            }
            return kept;
        }

        function refresh() {
            const next = joined(entries);
            if (text === next)
                return;
            writing = true;
            text = next;
            writing = false;
        }

        Component.onCompleted: refresh()
        onEntriesChanged: if (!activeFocus)
            refresh()
        onEditingFinished: if (!writing)
            edited(commit())

        signal edited(var lines)
    }

    component SettingBox: CheckBox {
        font.pixelSize: theme.textSize
        Material.roundedScale: theme.radius
        spacing: 8
    }

    contentItem: Flickable {
        id: scroller
        implicitWidth: 520
        implicitHeight: Math.min(480, host.implicitHeight)
        contentWidth: width
        contentHeight: host.implicitHeight
        clip: true
        flickableDirection: Flickable.VerticalFlick
        boundsBehavior: Flickable.StopAtBounds
        LayoutMirroring.enabled: Qt.application.layoutDirection === Qt.RightToLeft
        LayoutMirroring.childrenInherit: true

        ScrollBar.vertical: ScrollBar {
            // The list can be longer than the dialog: keep the scrollbar in
            // view so the clipped content is obvious.
            policy: scroller.contentHeight > scroller.height ? ScrollBar.AlwaysOn : ScrollBar.AsNeeded
            Material.roundedScale: theme.radius
        }

        Item {
            id: host
            width: scroller.width
            height: column.implicitHeight
            implicitHeight: column.implicitHeight

            ColumnLayout {
                id: column
                width: parent.width
                spacing: 8

                RowLayout {
                    Layout.fillWidth: true
                    spacing: 8

                    Label {
                        text: qsTr("Search roots")
                        font.bold: true
                        color: theme.foreground
                        wrapMode: Text.Wrap
                        Layout.fillWidth: true
                        Layout.alignment: Qt.AlignVCenter
                    }

                    Button {
                        text: qsTr("Add a folder")
                        font.pixelSize: theme.textSize
                        Material.roundedScale: theme.radius
                        onClicked: backend.pickRoot()
                    }
                }

                Repeater {
                    model: backend.settings.roots
                    delegate: RowLayout {
                        required property string modelData
                        Layout.fillWidth: true
                        spacing: 8

                        Text {
                            text: modelData
                            textFormat: Text.PlainText
                            elide: Text.ElideMiddle
                            color: theme.foreground
                            font.pixelSize: theme.textSize
                            Layout.fillWidth: true
                            Layout.alignment: Qt.AlignVCenter
                        }

                        Button {
                            text: qsTr("Remove")
                            font.pixelSize: theme.textSize
                            Material.roundedScale: theme.radius
                            onClicked: backend.settings.removeRoot(modelData)
                        }
                    }
                }

                Text {
                    text: backend.settings.validationError
                    textFormat: Text.PlainText
                    wrapMode: Text.Wrap
                    color: theme.colors.red
                    font.pixelSize: theme.textSize
                    visible: text.length > 0
                    Layout.fillWidth: true
                }

                Label {
                    text: qsTr("Excluded names")
                    font.bold: true
                    color: theme.foreground
                    wrapMode: Text.Wrap
                    Layout.fillWidth: true
                    Layout.topMargin: 8
                }

                ExcludeListField {
                    id: excludeNamesField
                    entries: backend.settings.excludeNames
                    Layout.fillWidth: true
                    Layout.minimumHeight: theme.textSize * 6 + 16
                    Layout.preferredHeight: theme.textSize * 6 + 16
                    Layout.maximumHeight: theme.textSize * 6 + 16
                    onEdited: function (lines) {
                        backend.settings.excludeNames = lines;
                    }
                }

                RowLayout {
                    Layout.fillWidth: true
                    Layout.topMargin: 8
                    spacing: 8

                    Label {
                        text: qsTr("Excluded paths")
                        font.bold: true
                        color: theme.foreground
                        wrapMode: Text.Wrap
                        Layout.fillWidth: true
                        Layout.alignment: Qt.AlignVCenter
                    }

                    Button {
                        text: qsTr("Add a folder")
                        font.pixelSize: theme.textSize
                        Material.roundedScale: theme.radius
                        onClicked: backend.pickExcludePath()
                    }
                }

                Repeater {
                    model: backend.settings.excludePaths
                    delegate: RowLayout {
                        required property string modelData
                        Layout.fillWidth: true
                        spacing: 8

                        Text {
                            text: modelData
                            textFormat: Text.PlainText
                            elide: Text.ElideMiddle
                            color: theme.foreground
                            font.pixelSize: theme.textSize
                            Layout.fillWidth: true
                            Layout.alignment: Qt.AlignVCenter
                        }

                        Button {
                            text: qsTr("Remove")
                            font.pixelSize: theme.textSize
                            Material.roundedScale: theme.radius
                            onClicked: backend.settings.removeExcludePath(modelData)
                        }
                    }
                }

                SettingBox {
                    text: qsTr("Index hidden files")
                    checked: backend.settings.indexHidden
                    Layout.fillWidth: true
                    Layout.topMargin: 8
                    onToggled: backend.settings.indexHidden = checked
                }

                SettingBox {
                    text: qsTr("Index file contents")
                    checked: backend.settings.indexContent
                    Layout.fillWidth: true
                    onToggled: backend.settings.indexContent = checked
                }

                SettingBox {
                    text: qsTr("Index tags")
                    checked: backend.settings.indexTags
                    Layout.fillWidth: true
                    onToggled: backend.settings.indexTags = checked
                }

                SettingBox {
                    text: qsTr("Keep offline volumes")
                    checked: backend.settings.keepOfflineVolumes
                    Layout.fillWidth: true
                    onToggled: backend.settings.keepOfflineVolumes = checked
                }

                SettingBox {
                    text: qsTr("Overlay mode")
                    checked: backend.settings.windowMode === "overlay"
                    Layout.fillWidth: true
                    onToggled: backend.settings.windowMode = checked ? "overlay" : "window"
                }

                SettingBox {
                    text: qsTr("Keep running in the background")
                    checked: backend.settings.residentMode
                    Layout.fillWidth: true
                    onToggled: backend.settings.residentMode = checked
                }

                SettingBox {
                    text: qsTr("Live index for the command line")
                    checked: backend.settings.enableLiveSocket
                    Layout.fillWidth: true
                    onToggled: backend.settings.enableLiveSocket = checked
                }

                RowLayout {
                    Layout.fillWidth: true
                    Layout.topMargin: 4
                    spacing: 12

                    Label {
                        text: qsTr("Maximum results")
                        color: theme.foreground
                        wrapMode: Text.Wrap
                        Layout.fillWidth: true
                    }

                    SpinBox {
                        id: maxResultsBox
                        from: 1
                        to: 1000
                        editable: true
                        wheelEnabled: false
                        value: backend.settings.maxResults
                        font.pixelSize: theme.textSize
                        Material.roundedScale: theme.radius
                        onValueModified: backend.settings.maxResults = value
                    }
                }

                Button {
                    text: qsTr("Reindex")
                    font.pixelSize: theme.textSize
                    Material.roundedScale: theme.radius
                    Layout.fillWidth: true
                    Layout.topMargin: 4
                    onClicked: backend.reindex()
                }

                Button {
                    text: qsTr("Compact the index")
                    font.pixelSize: theme.textSize
                    Material.roundedScale: theme.radius
                    Layout.fillWidth: true
                    onClicked: backend.compact()
                }

                Label {
                    text: qsTr("Diagnostics")
                    font.bold: true
                    color: theme.foreground
                    wrapMode: Text.Wrap
                    Layout.fillWidth: true
                    Layout.topMargin: 8
                }

                RowLayout {
                    Layout.fillWidth: true
                    spacing: 8

                    Label {
                        text: qsTr("Files indexed")
                        color: theme.colors.muted
                        Layout.alignment: Qt.AlignTop
                    }

                    Text {
                        text: counted(backend.fileCount)
                        textFormat: Text.PlainText
                        color: theme.foreground
                        font.pixelSize: theme.textSize
                        Layout.fillWidth: true
                    }
                }

                RowLayout {
                    Layout.fillWidth: true
                    spacing: 8

                    Label {
                        text: qsTr("Live socket")
                        color: theme.colors.muted
                        Layout.alignment: Qt.AlignTop
                    }

                    Text {
                        text: backend.liveSocketPath
                        textFormat: Text.PlainText
                        wrapMode: Text.Wrap
                        color: theme.foreground
                        font.pixelSize: theme.textSize
                        Layout.fillWidth: true
                    }
                }

                Text {
                    text: backend.statusMessage
                    textFormat: Text.PlainText
                    wrapMode: Text.Wrap
                    color: theme.foreground
                    font.pixelSize: theme.textSize
                    visible: text.length > 0
                    Layout.fillWidth: true
                }

                Text {
                    text: backend.engineError
                    textFormat: Text.PlainText
                    wrapMode: Text.Wrap
                    color: theme.colors.red
                    font.pixelSize: theme.textSize
                    visible: text.length > 0
                    Layout.fillWidth: true
                }
            }
        }
    }

    function counted(n) {
        // Read the language so a catalog switch rewrites the digits.
        void translator.language;
        return Number(n).toLocaleString(Qt.locale(), "f", 0);
    }
}
