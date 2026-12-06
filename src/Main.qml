import QtQuick
import QtQuick.Controls
import QtQuick.Controls.Material
import QtQuick.Layouts

ApplicationWindow {
    id: win
    visible: launchVisible
    width: 980
    height: 640
    minimumWidth: 720
    minimumHeight: 460
    color: theme.background
    title: qsTr("Findit")
    font.pixelSize: theme.textSize

    Material.theme: theme.light ? Material.Light : Material.Dark
    Material.accent: theme.accent
    Material.background: theme.background
    Material.foreground: theme.foreground

    readonly property bool rightToLeft: Qt.application.layoutDirection === Qt.RightToLeft
    readonly property bool overlayVisible: discardDialog.visible || settingsDialog.visible
                                            || whyRanked.visible || shortcutHelp.visible
    readonly property bool previewEditing: backend.preview.editing
    readonly property bool editorFocused: previewPane.editorActive

    function baseName(path) {
        if (!path)
            return ""
        let trimmed = path
        while (trimmed.length > 1 && (trimmed.endsWith("/") || trimmed.endsWith("\\")))
            trimmed = trimmed.slice(0, -1)
        const slash = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"))
        return slash >= 0 ? trimmed.slice(slash + 1) : trimmed
    }

    function pullQuery() {
        if (searchField.text === backend.query)
            return
        searchField.syncing = true
        searchField.text = backend.query
        searchField.syncing = false
    }

    function toggleHelp() {
        if (shortcutHelp.opened)
            shortcutHelp.close()
        else
            shortcutHelp.open()
    }

    // Buttons always resolveDiscard. With no pending action, discard only
    // cancels the edit; save failure leaves the dialog open.
    function finishDiscard(choice) {
        backend.resolveDiscard(choice)
        if (choice === "save" && backend.preview.dirty)
            return
        discardDialog.choiceMade = true
        discardDialog.close()
        if (choice === "save" || choice === "discard")
            searchField.forceActiveFocus()
    }

    function escapePressed() {
        if (win.overlayVisible)
            return
        if (backend.preview.dirty) {
            discardDialog.open()
            return
        }
        if (backend.query !== "") {
            backend.clearQuery()
            return
        }
        if (backend.residentMode) {
            win.visible = false
            return
        }
        Qt.quit()
    }

    Shortcut {
        sequences: ["Down"]
        enabled: !win.overlayVisible && !win.editorFocused
        onActivated: backend.moveSelection(1)
    }
    Shortcut {
        sequences: ["Ctrl+N"]
        enabled: !win.overlayVisible && !win.editorFocused
        onActivated: backend.moveSelection(1)
    }
    Shortcut {
        sequences: ["Up"]
        enabled: !win.overlayVisible && !win.editorFocused
        onActivated: backend.moveSelection(-1)
    }
    Shortcut {
        sequences: ["Ctrl+P"]
        enabled: !win.overlayVisible && !win.editorFocused
        onActivated: backend.moveSelection(-1)
    }
    Shortcut {
        sequences: ["PgDown", "Page Down"]
        enabled: !win.overlayVisible && !win.editorFocused
        onActivated: backend.pageSelection(1)
    }
    Shortcut {
        sequences: ["PgUp", "Page Up"]
        enabled: !win.overlayVisible && !win.editorFocused
        onActivated: backend.pageSelection(-1)
    }
    Shortcut {
        sequences: ["Shift+PgDown", "Shift+Page Down"]
        enabled: !win.overlayVisible && !(win.previewEditing && win.editorFocused)
        onActivated: backend.nextPdfPage()
    }
    Shortcut {
        sequences: ["Shift+PgUp", "Shift+Page Up"]
        enabled: !win.overlayVisible && !(win.previewEditing && win.editorFocused)
        onActivated: backend.prevPdfPage()
    }
    Shortcut {
        sequences: ["Return", "Enter"]
        enabled: !win.overlayVisible && !win.previewEditing
        onActivated: backend.openSelected()
    }
    Shortcut {
        sequences: ["Ctrl+Return", "Ctrl+Enter"]
        enabled: !win.overlayVisible
        onActivated: backend.openSelectedInEditor()
    }
    Shortcut {
        sequences: ["Ctrl+Shift+Return", "Ctrl+Shift+Enter"]
        enabled: !win.overlayVisible
        onActivated: backend.revealSelected()
    }
    Shortcut {
        sequences: ["Ctrl+C"]
        enabled: !win.overlayVisible && !win.previewEditing && searchField.selectedText.length === 0
        onActivated: backend.copySelectedPath()
    }
    Shortcut {
        sequences: ["Ctrl+E"]
        enabled: !win.overlayVisible
        onActivated: {
            const entering = !backend.preview.editing
            backend.togglePreviewEdit()
            if (entering && backend.preview.editing)
                previewPane.focusEditor()
            else
                searchField.forceActiveFocus()
        }
    }
    Shortcut {
        sequences: ["Ctrl+S"]
        enabled: !win.overlayVisible
        onActivated: backend.savePreview()
    }
    Shortcut {
        sequences: ["Ctrl+G"]
        enabled: !win.overlayVisible
        onActivated: backend.nextSnippet()
    }
    Shortcut {
        sequences: ["Ctrl+Shift+G"]
        enabled: !win.overlayVisible
        onActivated: backend.prevSnippet()
    }
    Shortcut {
        sequences: ["Ctrl+I"]
        enabled: !win.overlayVisible
        onActivated: whyRanked.open()
    }
    Shortcut {
        sequences: ["Ctrl+Backspace"]
        enabled: !win.overlayVisible && !win.previewEditing
        onActivated: backend.trashSelected()
    }
    Shortcut {
        sequences: [StandardKey.Undo]
        enabled: !win.overlayVisible && !win.previewEditing
        onActivated: backend.undoTrash()
    }
    Shortcut {
        sequences: ["Ctrl+L"]
        enabled: !win.overlayVisible
        onActivated: {
            searchField.forceActiveFocus()
            searchField.selectAll()
        }
    }
    Shortcut {
        // `sequence` (not only `sequences`) so `omarchy agent look app --keys` can find it.
        sequence: "Ctrl+,"
        enabled: !win.overlayVisible
        onActivated: settingsDialog.open()
    }
    Shortcut {
        sequence: "F1"
        onActivated: win.toggleHelp()
    }
    Shortcut {
        sequences: ["Ctrl+?", "Ctrl+Shift+/"]
        onActivated: win.toggleHelp()
    }
    Shortcut {
        sequences: ["Escape"]
        enabled: !win.overlayVisible
        onActivated: win.escapePressed()
    }
    Shortcut {
        sequences: ["Ctrl+Q"]
        onActivated: {
            if (backend.preview.dirty)
                backend.requestClose("quit")
            else
                Qt.quit()
        }
    }

    Connections {
        target: backend
        function onQueryChanged() { win.pullQuery() }
        function onRequestHide() { win.visible = false }
        function onRequestQuit() { Qt.quit() }
        function onRequestFocusSearch() {
            searchField.forceActiveFocus()
            searchField.selectAll()
        }
        function onOpenSettings() { settingsDialog.open() }
        function onOpenWhyRanked() { whyRanked.open() }
        function onOpenHelp() { shortcutHelp.open() }
        function onAskDiscard() { discardDialog.open() }
    }

    Component.onCompleted: {
        win.pullQuery()
        searchField.ready = true
        searchField.forceActiveFocus()
    }

    Item {
        anchors.fill: parent
        LayoutMirroring.enabled: win.rightToLeft
        LayoutMirroring.childrenInherit: true

        ColumnLayout {
            anchors.fill: parent
            spacing: 0

            Rectangle {
                Layout.fillWidth: true
                Layout.preferredHeight: 56
                color: theme.background

                RowLayout {
                    anchors.fill: parent
                    anchors.leftMargin: 12
                    anchors.rightMargin: 8
                    spacing: 8

                    PlainText {
                        text: "⌕"
                        color: searchField.activeFocus ? theme.accent : (theme.colors.muted || theme.foreground)
                        font.pixelSize: theme.textSize + 6
                        Layout.alignment: Qt.AlignVCenter
                    }

                    TextField {
                        id: searchField
                        objectName: "searchField"
                        // Ignore the initial empty text so it cannot wipe a query
                        // that was set before the window finished loading.
                        property bool ready: false
                        property bool syncing: false
                        Layout.fillWidth: true
                        Layout.alignment: Qt.AlignVCenter
                        font.pixelSize: theme.textSize + 4
                        color: theme.foreground
                        selectByMouse: true
                        leftPadding: 10
                        rightPadding: 10
                        topPadding: 0
                        bottomPadding: 0
                        verticalAlignment: TextInput.AlignVCenter
                        Material.roundedScale: theme.radius
                        background: Rectangle {
                            implicitWidth: 160
                            implicitHeight: Math.max(36, searchField.font.pixelSize + 18)
                            color: theme.colors.lighter_background || theme.background
                            border.color: searchField.activeFocus ? theme.accent : theme.colors.selection
                            border.width: 1
                            radius: theme.radius
                        }
                        onTextChanged: {
                            if (!ready || syncing || text === backend.query)
                                return
                            backend.setQuery(text)
                        }

                        // The Material style floats placeholderText onto the
                        // border on focus. Draw the hint ourselves so it stays
                        // inside the field, vertically centered, in every
                        // language. Text.AlignLeft mirrors under LayoutMirroring.
                        PlainText {
                            anchors.fill: parent
                            anchors.leftMargin: searchField.leftPadding
                            anchors.rightMargin: searchField.rightPadding
                            verticalAlignment: Text.AlignVCenter
                            horizontalAlignment: Text.AlignLeft
                            elide: Text.ElideRight
                            visible: searchField.text.length === 0
                            text: qsTr("Search files, content:, ext:, dm:7d, size:>1mb…")
                            color: theme.colors.muted || theme.foreground
                            font.pixelSize: searchField.font.pixelSize
                        }
                    }

                    Rectangle {
                        id: scopeChip
                        objectName: "scopeChip"
                        property string text: win.baseName(backend.activeScope)
                        visible: backend.activeScope !== ""
                        Layout.alignment: Qt.AlignVCenter
                        Layout.preferredHeight: 28
                        Layout.preferredWidth: Math.min(300, scopeName.implicitWidth + clearScope.implicitWidth + 18)
                        Layout.maximumWidth: 320
                        radius: theme.radius
                        color: theme.colors.selection

                        RowLayout {
                            anchors.fill: parent
                            anchors.leftMargin: 8
                            anchors.rightMargin: 2
                            spacing: 0

                            PlainText {
                                id: scopeName
                                text: scopeChip.text
                                color: theme.foreground
                                font.pixelSize: theme.textSize
                                elide: Text.ElideRight
                                Layout.fillWidth: true
                                Layout.maximumWidth: 160
                            }
                            ToolButton {
                                id: clearScope
                                text: qsTr("Clear scope")
                                flat: true
                                focusPolicy: Qt.NoFocus
                                font.pixelSize: theme.textSize
                                padding: 4
                                Material.roundedScale: theme.radius
                                Layout.alignment: Qt.AlignVCenter
                                onClicked: backend.clearScope()
                            }
                        }
                    }

                    Rectangle {
                        visible: backend.filterErrorOffset > 0
                        Layout.alignment: Qt.AlignVCenter
                        Layout.preferredWidth: filterLabel.implicitWidth + 12
                        Layout.preferredHeight: filterLabel.implicitHeight + 6
                        radius: theme.radius
                        color: theme.colors.red

                        PlainText {
                            id: filterLabel
                            anchors.centerIn: parent
                            text: qsTr("Filter error")
                            color: theme.background
                            font.bold: true
                            font.pixelSize: theme.textSize
                        }
                    }

                    PlainText {
                        Layout.alignment: Qt.AlignVCenter
                        color: theme.colors.muted || theme.foreground
                        font.pixelSize: theme.textSize
                        text: qsTr("%1 · %2 ms").arg(backend.hitCount).arg(
                                  backend.elapsedMs.toLocaleString(Qt.locale(translator.language), "f", 1))
                    }

                    Button {
                        objectName: "settingsButton"
                        text: qsTr("Settings")
                        flat: true
                        focusPolicy: Qt.NoFocus
                        Material.roundedScale: theme.radius
                        Layout.alignment: Qt.AlignVCenter
                        onClicked: settingsDialog.open()
                    }

                    Button {
                        objectName: "helpButton"
                        text: qsTr("Help")
                        flat: true
                        focusPolicy: Qt.NoFocus
                        Material.roundedScale: theme.radius
                        Layout.alignment: Qt.AlignVCenter
                        onClicked: shortcutHelp.open()
                    }
                }
            }

            Rectangle {
                Layout.fillWidth: true
                Layout.preferredHeight: 1
                color: theme.colors.selection
            }

            RowLayout {
                Layout.fillWidth: true
                Layout.fillHeight: true
                spacing: 0

                Rectangle {
                    Layout.preferredWidth: Math.round(win.width * 0.44)
                    Layout.fillHeight: true
                    color: theme.colors.lighter_background || theme.background

                    ListView {
                        id: resultsList
                        objectName: "resultsList"
                        anchors.fill: parent
                        clip: true
                        boundsBehavior: Flickable.StopAtBounds
                        model: backend.results
                        delegate: ResultRow {}
                        spacing: 1
                        keyNavigationEnabled: false
                        highlightMoveDuration: 0
                        currentIndex: backend.selectedRow
                        onCurrentIndexChanged: {
                            if (currentIndex >= 0)
                                positionViewAtIndex(currentIndex, ListView.Contain)
                        }

                        ScrollBar.vertical: ScrollBar {
                            policy: ScrollBar.AsNeeded
                            Material.roundedScale: theme.radius
                        }
                    }

                    PlainText {
                        objectName: "emptyState"
                        anchors.centerIn: parent
                        width: parent.width - 32
                        visible: resultsList.count === 0
                        horizontalAlignment: Text.AlignHCenter
                        wrapMode: Text.Wrap
                        color: theme.colors.muted || theme.foreground
                        font.pixelSize: theme.textSize
                        text: backend.indexing ? qsTr("Indexing your files…")
                              : backend.query === "" ? qsTr("Type to search")
                              : qsTr("No matching files")
                    }
                }

                Rectangle {
                    Layout.preferredWidth: 1
                    Layout.fillHeight: true
                    color: theme.colors.selection
                }

                PreviewPane {
                    id: previewPane
                    Layout.fillWidth: true
                    Layout.fillHeight: true
                }
            }

            Rectangle {
                Layout.fillWidth: true
                Layout.preferredHeight: 1
                color: theme.colors.selection
            }

            Rectangle {
                Layout.fillWidth: true
                Layout.preferredHeight: 34
                color: theme.background

                RowLayout {
                    anchors.fill: parent
                    anchors.leftMargin: 12
                    anchors.rightMargin: 12
                    spacing: 8

                    Rectangle {
                        Layout.preferredWidth: 8
                        Layout.preferredHeight: 8
                        Layout.maximumWidth: 8
                        Layout.maximumHeight: 8
                        Layout.alignment: Qt.AlignVCenter
                        radius: 4
                        color: backend.watcherDegraded ? theme.colors.red
                               : backend.indexing ? theme.colors.yellow
                               : theme.colors.green
                    }

                    PlainText {
                        objectName: "statusText"
                        Layout.fillWidth: true
                        Layout.minimumWidth: 0
                        elide: Text.ElideRight
                        verticalAlignment: Text.AlignVCenter
                        color: theme.colors.muted || theme.foreground
                        font.pixelSize: theme.textSize
                        text: backend.watcherDegraded
                              ? qsTr("Watcher degraded (increase fs.inotify.max_user_watches)")
                              : backend.indexing
                                ? qsTr("Indexing… %1 seen").arg(backend.walkFilesSeen)
                                : qsTr("Ready · %1 files").arg(backend.fileCount)
                    }

                    PlainText {
                        Layout.minimumWidth: 0
                        Layout.maximumWidth: Math.max(160, Math.round(win.width * 0.52))
                        elide: Text.ElideRight
                        verticalAlignment: Text.AlignVCenter
                        color: theme.colors.muted || theme.foreground
                        font.pixelSize: theme.textSize
                        text: qsTr("Enter Open · Ctrl+Enter Editor · Ctrl+E Edit · Ctrl+I Info · F1 Help")
                    }
                }
            }
        }

        Rectangle {
            visible: toastLabel.visible
            anchors.horizontalCenter: parent.horizontalCenter
            anchors.bottom: parent.bottom
            anchors.bottomMargin: 46
            radius: theme.radius
            color: theme.foreground
            width: Math.min(win.width - 48, toastLabel.implicitWidth + 24)
            height: toastLabel.implicitHeight + 12

            PlainText {
                id: toastLabel
                objectName: "toast"
                visible: text !== ""
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                anchors.leftMargin: 12
                anchors.rightMargin: 12
                horizontalAlignment: Text.AlignHCenter
                elide: Text.ElideMiddle
                text: backend.toast
                color: theme.background
                font.pixelSize: theme.textSize
            }
        }
    }

    SettingsDialog {
        id: settingsDialog
        objectName: "settingsDialog"
    }

    WhyRankedPopup {
        id: whyRanked
        objectName: "whyRanked"
    }

    ShortcutHelpPopup {
        id: shortcutHelp
        objectName: "shortcutHelp"
    }

    Dialog {
        id: discardDialog
        objectName: "discardDialog"
        modal: true
        focus: true
        title: qsTr("Unsaved changes")
        anchors.centerIn: Overlay.overlay
        padding: 20
        closePolicy: Popup.CloseOnEscape
        Material.theme: theme.light ? Material.Light : Material.Dark
        Material.accent: theme.accent
        Material.background: theme.background
        Material.foreground: theme.foreground
        Material.roundedScale: theme.radius

        property bool choiceMade: false

        background: Rectangle {
            color: theme.background
            border.color: theme.colors.selection
            border.width: 1
            radius: theme.radius
        }

        onOpened: discardSave.forceActiveFocus()
        onRejected: {
            if (choiceMade) {
                choiceMade = false
                return
            }
            backend.resolveDiscard("cancel")
        }
        onClosed: choiceMade = false

        // A layout here ties implicitWidth to the dialog width and loops.
        contentItem: Item {
            implicitWidth: 440
            implicitHeight: discardQuestion.implicitHeight
            LayoutMirroring.enabled: win.rightToLeft
            LayoutMirroring.childrenInherit: true

            PlainText {
                id: discardQuestion
                width: parent.width
                text: qsTr("Save changes to %1?").arg(backend.preview.path)
                color: theme.foreground
                font.pixelSize: theme.textSize
                wrapMode: Text.WrapAnywhere
            }
        }

        footer: Item {
            implicitWidth: discardButtons.implicitWidth
            implicitHeight: discardButtons.implicitHeight
            LayoutMirroring.enabled: win.rightToLeft
            LayoutMirroring.childrenInherit: true

            Row {
                id: discardButtons
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                spacing: 8

                Button {
                    id: discardCancel
                    objectName: "discardCancel"
                    text: qsTr("Cancel")
                    Material.roundedScale: theme.radius
                    onClicked: win.finishDiscard("cancel")
                    Keys.onReturnPressed: function(event) {
                        event.accepted = true
                        win.finishDiscard("cancel")
                    }
                    Keys.onEnterPressed: function(event) {
                        event.accepted = true
                        win.finishDiscard("cancel")
                    }
                }

                Button {
                    id: discardDiscard
                    objectName: "discardDiscard"
                    text: qsTr("Discard")
                    Material.roundedScale: theme.radius
                    onClicked: win.finishDiscard("discard")
                    Keys.onReturnPressed: function(event) {
                        event.accepted = true
                        win.finishDiscard("discard")
                    }
                    Keys.onEnterPressed: function(event) {
                        event.accepted = true
                        win.finishDiscard("discard")
                    }
                }

                Button {
                    id: discardSave
                    objectName: "discardSave"
                    text: qsTr("Save")
                    highlighted: true
                    Material.roundedScale: theme.radius
                    onClicked: win.finishDiscard("save")
                    Keys.onReturnPressed: function(event) {
                        event.accepted = true
                        win.finishDiscard("save")
                    }
                    Keys.onEnterPressed: function(event) {
                        event.accepted = true
                        win.finishDiscard("save")
                    }
                    contentItem: PlainText {
                        text: discardSave.text
                        font: discardSave.font
                        color: theme.accentForeground
                        horizontalAlignment: Text.AlignHCenter
                        verticalAlignment: Text.AlignVCenter
                    }
                }
            }
        }
    }
}
