import QtQuick
import QtQuick.Layouts

// One search hit. Filenames stay plain text; match spans are separate runs.
Item {
    id: row

    required property int index
    required property string basename
    required property string parentDir
    required property string formattedSize
    required property string formattedDate
    required property string kindIcon
    required property bool isDeleted
    required property bool isRenamed
    required property bool isContentMatch
    required property bool isOffline
    required property var basenameRuns

    readonly property var nameRuns: basenameRuns && basenameRuns.length > 0
                                    ? basenameRuns
                                    : [{ text: basename, matched: false }]

    function iconGlyph(kind) {
        if (kind === "folder")
            return "▸"
        if (kind === "symlink")
            return "↗"
        if (kind === "package")
            return "▣"
        return "·"
    }

    width: ListView.view ? ListView.view.width : 0
    implicitHeight: body.implicitHeight + 12
    height: implicitHeight

    Rectangle {
        anchors.fill: parent
        anchors.leftMargin: 4
        anchors.rightMargin: 4
        anchors.topMargin: 1
        anchors.bottomMargin: 1
        radius: Math.min(4, theme.radius)
        color: row.ListView.isCurrentItem ? theme.colors.selection : "transparent"
    }

    ColumnLayout {
        id: body
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.top: parent.top
        anchors.leftMargin: 12
        anchors.rightMargin: 12
        anchors.topMargin: 6
        spacing: 2

        RowLayout {
            Layout.fillWidth: true
            spacing: 8

            PlainText {
                text: row.iconGlyph(row.kindIcon)
                color: theme.colors.muted || theme.foreground
                font.pixelSize: theme.textSize
                Layout.alignment: Qt.AlignVCenter
            }

            Row {
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                spacing: 0
                clip: true

                Repeater {
                    model: row.nameRuns
                    delegate: PlainText {
                        required property var modelData
                        text: modelData.text !== undefined && modelData.text !== null ? String(modelData.text) : ""
                        color: modelData.matched ? theme.accent : theme.foreground
                        font.bold: !!modelData.matched
                        font.pixelSize: theme.textSize
                    }
                }
            }

            PlainText {
                text: row.formattedSize
                color: theme.colors.muted || theme.foreground
                font.pixelSize: theme.textSize
                Layout.alignment: Qt.AlignVCenter
            }
        }

        RowLayout {
            Layout.fillWidth: true
            spacing: 8

            PlainText {
                text: row.parentDir
                color: theme.colors.muted || theme.foreground
                font.pixelSize: theme.textSize
                elide: Text.ElideRight
                Layout.fillWidth: true
                Layout.minimumWidth: 0
            }

            PlainText {
                text: row.formattedDate
                color: theme.colors.muted || theme.foreground
                font.pixelSize: theme.textSize
                Layout.alignment: Qt.AlignVCenter
            }
        }

        RowLayout {
            visible: row.isDeleted || row.isRenamed || row.isContentMatch || row.isOffline
            Layout.fillWidth: true
            spacing: 8

            PlainText {
                visible: row.isDeleted
                text: qsTr("Deleted")
                color: theme.colors.red
                font.bold: true
                font.pixelSize: theme.textSize
            }
            PlainText {
                visible: row.isRenamed
                text: qsTr("Renamed")
                color: theme.colors.yellow
                font.bold: true
                font.pixelSize: theme.textSize
            }
            PlainText {
                visible: row.isContentMatch
                text: qsTr("Content match")
                color: theme.colors.blue
                font.bold: true
                font.pixelSize: theme.textSize
            }
            PlainText {
                visible: row.isOffline
                text: qsTr("Offline")
                color: theme.colors.orange
                font.bold: true
                font.pixelSize: theme.textSize
            }
        }
    }

    MouseArea {
        anchors.fill: parent
        preventStealing: true
        onClicked: backend.selectRow(row.index)
        onDoubleClicked: backend.openSelected()
    }
}
