import QtQuick
import QtQuick.Controls
import QtQuick.Controls.Material
import QtQuick.Layouts
import QtMultimedia

Item {
    id: pane
    objectName: "previewPane"

    readonly property string kind: backend.preview.kind
    readonly property bool textKind: kind === "text" || kind === "code" || kind === "markdown"
    readonly property bool editorActive: previewEditor.activeFocus
    property bool playMedia: false
    property string mediaError: ""
    property string armedMedia: ""
    property string loadedPath: ""
    property string loadedKind: ""
    property bool documentScheduled: false
    property bool suppressEdit: false
    property int shownSnippet: -2

    function fileUrl(path) {
        if (!path)
            return ""
        if (path.startsWith("file:"))
            return path
        let encoded = ""
        for (let i = 0; i < path.length; ++i) {
            const code = path.charCodeAt(i)
            const ch = path.charAt(i)
            const safe = (code >= 48 && code <= 57)
                    || (code >= 65 && code <= 90)
                    || (code >= 97 && code <= 122)
                    || ch === "/" || ch === "-" || ch === "_" || ch === "." || ch === "~"
            encoded += safe ? ch : encodeURIComponent(ch)
        }
        return "file://" + encoded
    }

    function focusEditor() {
        previewEditor.forceActiveFocus()
    }

    function noteMedia() {
        const key = backend.preview.kind === "media" ? backend.preview.path : ""
        if (key === armedMedia)
            return
        playMedia = false
        mediaError = ""
        armedMedia = key
    }

    // prepareDocument owns the document text. Call it only when the file changes,
    // after the markdown/plain format binding has settled.
    function syncDocument() {
        const k = backend.preview.kind
        if (k !== "text" && k !== "code" && k !== "markdown") {
            loadedPath = ""
            loadedKind = ""
            return
        }
        if (backend.preview.path === loadedPath && k === loadedKind)
            return
        if (!previewEditor.textDocument)
            return
        if (documentScheduled)
            return
        documentScheduled = true
        Qt.callLater(pane.applyDocument)
    }

    function applyDocument() {
        documentScheduled = false
        const preview = backend.preview
        const k = preview.kind
        if (k !== "text" && k !== "code" && k !== "markdown")
            return
        if (!previewEditor.textDocument)
            return
        if (preview.path === loadedPath && k === loadedKind)
            return
        suppressEdit = true
        preview.prepareDocument(previewEditor.textDocument)
        suppressEdit = false
        loadedPath = preview.path
        loadedKind = k
        shownSnippet = -2
        revealSnippet()
    }

    function revealSnippet() {
        const index = backend.preview.snippetIndex
        if (index === shownSnippet)
            return
        shownSnippet = index
        if (!textKind || index < 0)
            return
        const list = backend.preview.snippets
        if (!list || index >= list.length)
            return
        const entry = list[index]
        const lineNo = Number(entry.line)
        if (!lineNo || lineNo < 1)
            return
        const body = previewEditor.text
        let pos = 0
        let line = 1
        while (line < lineNo && pos < body.length) {
            const next = body.indexOf("\n", pos)
            if (next < 0) {
                pos = body.length
                break
            }
            pos = next + 1
            line += 1
        }
        const col = Number(entry.col)
        if (col > 1)
            pos += col - 1
        previewEditor.cursorPosition = Math.max(0, Math.min(pos, body.length))
        const rect = previewEditor.positionToRectangle(previewEditor.cursorPosition)
        if (rect.y < previewBody.contentY
                || rect.y + rect.height > previewBody.contentY + previewBody.height)
            previewBody.contentY = Math.max(0, rect.y - 24)
    }

    function onPreviewChanged() {
        noteMedia()
        syncDocument()
        if (backend.preview.snippetIndex !== shownSnippet)
            Qt.callLater(pane.revealSnippet)
    }

    Connections {
        target: backend.preview
        function onChanged() {
            pane.onPreviewChanged()
        }
    }

    component MetaLine: PlainText {
        Layout.fillWidth: true
        color: theme.colors.muted || theme.foreground
        font.pixelSize: theme.textSize
        elide: Text.ElideMiddle
    }

    PlainText {
        anchors.centerIn: parent
        visible: pane.kind === "empty" || pane.kind === ""
        text: qsTr("Nothing to preview")
        color: theme.colors.muted || theme.foreground
        font.pixelSize: theme.textSize
        horizontalAlignment: Text.AlignHCenter
    }

    ColumnLayout {
        anchors.fill: parent
        anchors.margins: 16
        spacing: 8
        visible: pane.kind !== "empty" && pane.kind !== ""

        PlainText {
            visible: backend.preview.path !== ""
            text: backend.preview.path
            color: theme.colors.muted || theme.foreground
            font.pixelSize: theme.textSize
            elide: Text.ElideMiddle
            Layout.fillWidth: true
        }

        PlainText {
            visible: backend.preview.symlinkTarget !== ""
            text: backend.preview.symlinkTarget
            color: theme.colors.blue
            font.pixelSize: theme.textSize
            elide: Text.ElideMiddle
            Layout.fillWidth: true
        }

        PlainText {
            visible: backend.preview.offline
            text: qsTr("Offline")
            color: theme.colors.orange
            font.bold: true
            font.pixelSize: theme.textSize
            Layout.fillWidth: true
        }

        ColumnLayout {
            visible: pane.kind === "unavailable"
            Layout.fillWidth: true
            spacing: 6

            PlainText {
                text: qsTr("This file is not available")
                color: theme.foreground
                font.pixelSize: theme.textSize
                wrapMode: Text.Wrap
                Layout.fillWidth: true
            }
            PlainText {
                visible: text !== ""
                text: backend.preview.error
                color: theme.colors.red
                font.pixelSize: theme.textSize
                wrapMode: Text.Wrap
                Layout.fillWidth: true
            }
        }

        ColumnLayout {
            visible: pane.kind === "binary"
            Layout.fillWidth: true
            spacing: 4

            PlainText {
                text: qsTr("This file is binary")
                color: theme.foreground
                font.pixelSize: theme.textSize
                Layout.fillWidth: true
            }
            MetaLine { text: backend.preview.sizeText }
            MetaLine { text: backend.preview.mtimeText }
            MetaLine { text: backend.preview.permissions }
            PlainText {
                visible: text !== ""
                text: backend.preview.error
                color: theme.colors.red
                font.pixelSize: theme.textSize
                wrapMode: Text.Wrap
                Layout.fillWidth: true
            }
        }

        ColumnLayout {
            visible: pane.kind === "directory"
            Layout.fillWidth: true
            Layout.fillHeight: true
            spacing: 6

            PlainText {
                text: qsTr("Directory")
                color: theme.foreground
                font.bold: true
                font.pixelSize: theme.textSize
                Layout.fillWidth: true
            }
            PlainText {
                text: qsTr("%Ln entries", "", backend.preview.directoryCount)
                color: theme.colors.muted || theme.foreground
                font.pixelSize: theme.textSize
                Layout.fillWidth: true
            }
            PlainText {
                visible: backend.preview.directoryTruncated
                text: qsTr("Truncated")
                color: theme.colors.yellow
                font.pixelSize: theme.textSize
                Layout.fillWidth: true
            }
            PlainText {
                visible: text !== ""
                text: backend.preview.error
                color: theme.colors.red
                font.pixelSize: theme.textSize
                wrapMode: Text.Wrap
                Layout.fillWidth: true
            }

            ListView {
                Layout.fillWidth: true
                Layout.fillHeight: true
                clip: true
                boundsBehavior: Flickable.StopAtBounds
                model: backend.preview.directoryEntries
                spacing: 2

                ScrollBar.vertical: ScrollBar {
                    policy: ScrollBar.AsNeeded
                    Material.roundedScale: theme.radius
                }

                delegate: Item {
                    required property var modelData
                    width: ListView.view ? ListView.view.width : 0
                    height: entryRow.implicitHeight + 4

                    RowLayout {
                        id: entryRow
                        anchors.left: parent.left
                        anchors.right: parent.right
                        anchors.verticalCenter: parent.verticalCenter
                        spacing: 8

                        PlainText {
                            text: modelData && modelData.name !== undefined && modelData.name !== null
                                  ? String(modelData.name) : ""
                            color: modelData && modelData.isDir ? theme.accent : theme.foreground
                            font.pixelSize: theme.textSize
                            elide: Text.ElideRight
                            Layout.fillWidth: true
                            Layout.minimumWidth: 0
                        }
                        PlainText {
                            text: modelData && modelData.sizeText !== undefined && modelData.sizeText !== null
                                  ? String(modelData.sizeText) : ""
                            color: theme.colors.muted || theme.foreground
                            font.pixelSize: theme.textSize
                        }
                    }
                }
            }
        }

        Item {
            visible: pane.kind === "image"
            Layout.fillWidth: true
            Layout.fillHeight: true

            Image {
                anchors.fill: parent
                fillMode: Image.PreserveAspectFit
                asynchronous: true
                cache: false
                source: pane.kind === "image" ? backend.preview.imageSource : ""
            }
        }

        PlainText {
            visible: pane.kind === "image" && text !== ""
            text: backend.preview.error
            color: theme.colors.red
            font.pixelSize: theme.textSize
            wrapMode: Text.Wrap
            Layout.fillWidth: true
        }

        ColumnLayout {
            visible: pane.kind === "pdf"
            Layout.fillWidth: true
            Layout.fillHeight: true
            spacing: 8

            Item {
                Layout.fillWidth: true
                Layout.fillHeight: true

                Image {
                    anchors.fill: parent
                    fillMode: Image.PreserveAspectFit
                    asynchronous: true
                    cache: false
                    source: pane.kind === "pdf" ? backend.preview.imageSource : ""
                }
            }

            PlainText {
                text: qsTr("Page %1 of %2").arg(backend.preview.pdfCurrentPage + 1).arg(backend.preview.pdfPageCount)
                color: theme.foreground
                font.pixelSize: theme.textSize
                horizontalAlignment: Text.AlignHCenter
                Layout.fillWidth: true
            }
            PlainText {
                visible: text !== ""
                text: backend.preview.error
                color: theme.colors.red
                font.pixelSize: theme.textSize
                wrapMode: Text.Wrap
                horizontalAlignment: Text.AlignHCenter
                Layout.fillWidth: true
            }
        }

        ColumnLayout {
            visible: pane.kind === "media"
            Layout.fillWidth: true
            Layout.fillHeight: true
            spacing: 6

            PlainText {
                visible: text !== ""
                text: backend.preview.mediaKind
                color: theme.foreground
                font.pixelSize: theme.textSize
                Layout.fillWidth: true
            }
            MetaLine { text: backend.preview.sizeText }
            MetaLine { text: backend.preview.mtimeText }
            MetaLine { text: backend.preview.permissions }

            Button {
                visible: !pane.playMedia
                text: qsTr("Play")
                flat: false
                focusPolicy: Qt.NoFocus
                Material.roundedScale: theme.radius
                onClicked: {
                    pane.mediaError = ""
                    pane.playMedia = true
                }
            }

            PlainText {
                visible: pane.mediaError !== ""
                text: pane.mediaError
                color: theme.colors.red
                font.pixelSize: theme.textSize
                wrapMode: Text.Wrap
                Layout.fillWidth: true
            }

            // MediaPlayer, VideoOutput, and AudioOutput exist only inside this
            // component, so Qt Multimedia is not constructed until Play.
            Loader {
                Layout.fillWidth: true
                Layout.fillHeight: active
                visible: active
                active: pane.playMedia && pane.kind === "media"
                sourceComponent: Component {
                    Item {
                        MediaPlayer {
                            id: player
                            audioOutput: audioOut
                            videoOutput: videoOut
                            source: pane.fileUrl(backend.preview.path)
                            autoPlay: true
                            onErrorOccurred: function(error, message) {
                                pane.mediaError = message ? String(message) : ""
                            }
                        }
                        AudioOutput { id: audioOut }
                        VideoOutput {
                            id: videoOut
                            anchors.fill: parent
                            visible: backend.preview.mediaKind === "video"
                            fillMode: VideoOutput.PreserveAspectFit
                        }
                    }
                }
            }
        }

        PlainText {
            visible: pane.textKind && backend.preview.truncated
            text: qsTr("Truncated")
            color: theme.colors.yellow
            font.pixelSize: theme.textSize
            Layout.fillWidth: true
        }

        PlainText {
            visible: pane.textKind && text !== ""
            text: backend.preview.error
            color: theme.colors.red
            font.pixelSize: theme.textSize
            wrapMode: Text.Wrap
            Layout.fillWidth: true
        }

        // TextArea does not scroll on its own. Attach it to this Flickable so
        // the background stays put and the scrollbar has a Flickable to bind.
        Flickable {
            id: previewBody
            objectName: "previewBody"
            readonly property string text: previewEditor.text
            visible: pane.textKind
            Layout.fillWidth: true
            Layout.fillHeight: true
            clip: true
            boundsBehavior: Flickable.StopAtBounds
            flickableDirection: Flickable.VerticalFlick
            contentWidth: width
            contentHeight: Math.max(height, previewEditor.contentHeight)

            TextArea.flickable: TextArea {
                id: previewEditor
                objectName: "previewEditor"
                width: previewBody.width
                readOnly: !backend.preview.editing
                textFormat: backend.preview.kind === "markdown" && !backend.preview.editing
                            ? Text.MarkdownText : Text.PlainText
                wrapMode: TextEdit.Wrap
                selectByMouse: true
                persistentSelection: true
                color: theme.foreground
                selectionColor: theme.accent
                selectedTextColor: theme.accentForeground
                font.pixelSize: theme.textSize
                font.family: pane.kind === "code" ? "monospace" : ""
                padding: 8
                Material.roundedScale: theme.radius
                background: Rectangle {
                    color: backend.preview.editing
                           ? (theme.colors.lighter_background || theme.background)
                           : "transparent"
                    border.color: backend.preview.editing ? theme.accent : "transparent"
                    border.width: backend.preview.editing ? 1 : 0
                    radius: theme.radius
                }

                // Editing reports the field text. prepareDocument's own listener
                // keeps the raw document text while this is suppressed.
                onTextChanged: {
                    if (pane.suppressEdit || !backend.preview.editing)
                        return
                    backend.preview.setEditedText(text)
                }

                Component.onCompleted: pane.syncDocument()
            }

            ScrollBar.vertical: ScrollBar {
                policy: ScrollBar.AsNeeded
                Material.roundedScale: theme.radius
            }
        }
    }
}
