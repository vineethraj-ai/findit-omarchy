import QtQuick
import QtQuick.Controls
import QtQuick.Controls.Material
import QtQuick.Layouts

Popup {
    id: whyRanked
    objectName: "whyRanked"
    anchors.centerIn: Overlay.overlay
    modal: true
    focus: true
    padding: 16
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

    property var info: ({})

    readonly property int hitFlags: info.hitFlags !== undefined && info.hitFlags !== null ? Number(info.hitFlags) : 0
    readonly property int fileFlags: info.fileFlags !== undefined && info.fileFlags !== null ? Number(info.fileFlags) : 0
    readonly property bool deleted: (hitFlags & (1 << 4)) !== 0
    readonly property bool renamed: (hitFlags & (1 << 5)) !== 0
    readonly property bool contentMatch: (hitFlags & (1 << 6)) !== 0
    readonly property bool repoActive: (hitFlags & (1 << 7)) !== 0
    readonly property bool offline: (fileFlags & (1 << 4)) !== 0
    readonly property bool hasRepo: {
        const repo = info.repo;
        if (repo === undefined || repo === null)
            return false;
        if (typeof repo !== "object" || Array.isArray(repo))
            return false;
        return true;
    }
    readonly property string repoName: hasRepo && info.repo.name !== undefined && info.repo.name !== null ? String(info.repo.name) : ""
    readonly property string repoRoot: hasRepo && info.repo.root !== undefined && info.repo.root !== null ? String(info.repo.root) : ""
    readonly property var historyEntries: {
        const history = info.history;
        if (!history || history.length === undefined)
            return [];
        return history;
    }
    readonly property bool showBadges: deleted || renamed || contentMatch || offline || repoActive

    function plain(value) {
        if (value === undefined || value === null)
            return "";
        return String(value);
    }

    function historyLine(entry) {
        if (!entry)
            return "";
        return plain(entry.kind) + "  " + plain(entry.from) + "  " + plain(entry.to);
    }

    onOpened: {
        const next = backend.whyRanked(backend.selectedRow);
        info = next && typeof next === "object" ? next : ({});
    }

    component FieldLine: RowLayout {
        property string caption
        property string value
        spacing: 8

        Label {
            text: caption
            font.bold: true
            color: theme.colors.muted
            Layout.alignment: Qt.AlignTop
        }

        Text {
            text: value
            textFormat: Text.PlainText
            wrapMode: Text.Wrap
            color: theme.foreground
            font.pixelSize: theme.textSize
            Layout.fillWidth: true
        }
    }

    component Badge: Rectangle {
        property string label
        width: badgeText.implicitWidth + 12
        height: badgeText.implicitHeight + 6
        radius: Math.min(4, theme.radius)
        color: theme.colors.selection

        Text {
            id: badgeText
            anchors.centerIn: parent
            text: label
            textFormat: Text.PlainText
            font.pixelSize: theme.textSize
            color: theme.foreground
        }
    }

    // An Item holds the implicit width. A ColumnLayout overwrites its own.
    contentItem: Item {
        implicitWidth: 520
        implicitHeight: body.implicitHeight
        LayoutMirroring.enabled: Qt.application.layoutDirection === Qt.RightToLeft
        LayoutMirroring.childrenInherit: true

        ColumnLayout {
            id: body
            width: parent.width
            spacing: 10

            Label {
                text: qsTr("Why this result")
                font.bold: true
                font.pixelSize: theme.textSize + 6
                color: theme.foreground
                elide: Text.ElideRight
                Layout.fillWidth: true
            }

            Flickable {
                Layout.fillWidth: true
                Layout.preferredHeight: Math.min(440, host.implicitHeight)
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
                    height: details.implicitHeight
                    implicitHeight: details.implicitHeight

                    ColumnLayout {
                        id: details
                        width: parent.width
                        spacing: 8

                        FieldLine {
                            caption: qsTr("Path")
                            value: whyRanked.plain(whyRanked.info.path)
                            Layout.fillWidth: true
                        }
                        FieldLine {
                            caption: qsTr("Score")
                            value: whyRanked.plain(whyRanked.info.score)
                            Layout.fillWidth: true
                        }
                        FieldLine {
                            caption: qsTr("Kind")
                            value: whyRanked.plain(whyRanked.info.kind)
                            Layout.fillWidth: true
                        }
                        FieldLine {
                            caption: qsTr("Size")
                            value: whyRanked.plain(whyRanked.info.size)
                            Layout.fillWidth: true
                        }
                        FieldLine {
                            caption: qsTr("Modified")
                            value: whyRanked.plain(whyRanked.info.modified)
                            Layout.fillWidth: true
                        }

                        Flow {
                            Layout.fillWidth: true
                            spacing: 6
                            visible: whyRanked.showBadges

                            Badge {
                                visible: whyRanked.deleted
                                label: qsTr("Deleted")
                            }
                            Badge {
                                visible: whyRanked.renamed
                                label: qsTr("Renamed")
                            }
                            Badge {
                                visible: whyRanked.contentMatch
                                label: qsTr("Content match")
                            }
                            Badge {
                                visible: whyRanked.offline
                                label: qsTr("Offline")
                            }
                            Badge {
                                visible: whyRanked.repoActive
                                label: qsTr("Active project")
                            }
                        }

                        Label {
                            text: qsTr("Repository")
                            font.bold: true
                            color: theme.foreground
                            visible: whyRanked.hasRepo
                            Layout.fillWidth: true
                            Layout.topMargin: 4
                        }

                        Text {
                            text: whyRanked.repoName
                            textFormat: Text.PlainText
                            wrapMode: Text.Wrap
                            color: theme.foreground
                            font.pixelSize: theme.textSize
                            visible: whyRanked.hasRepo
                            Layout.fillWidth: true
                        }

                        Text {
                            text: whyRanked.repoRoot
                            textFormat: Text.PlainText
                            wrapMode: Text.Wrap
                            color: theme.foreground
                            font.pixelSize: theme.textSize
                            visible: whyRanked.hasRepo
                            Layout.fillWidth: true
                        }

                        Label {
                            text: qsTr("History")
                            font.bold: true
                            color: theme.foreground
                            Layout.fillWidth: true
                            Layout.topMargin: 4
                        }

                        Label {
                            text: qsTr("No history")
                            color: theme.colors.muted
                            visible: whyRanked.historyEntries.length === 0
                            Layout.fillWidth: true
                        }

                        Repeater {
                            model: whyRanked.historyEntries
                            delegate: Text {
                                required property var modelData
                                text: whyRanked.historyLine(modelData)
                                textFormat: Text.PlainText
                                wrapMode: Text.Wrap
                                color: theme.foreground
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
