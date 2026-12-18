import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import QtQuick.Window
import Qt.labs.platform as Platform
import com.ffind.tray

ApplicationWindow {
    id: win
    width: 820
    height: 540
    minimumWidth: 480
    minimumHeight: 260
    title: "ffind"
    visible: false

    readonly property bool startHidden: finder.startHidden()
    readonly property string selfTest: finder.env("FFIND_TRAY_SELFTEST")
    property bool quitting: false

    function runSearch() {
        finder.search(queryField.text, caseBox.checked, ["", "f", "d"][kindBox.currentIndex])
    }
    function toggle() {
        if (win.visible && win.active) {
            win.hide()
        } else {
            win.show()
            win.raise()
            win.requestActivate()
            queryField.forceActiveFocus()
            queryField.selectAll()
        }
    }
    function row(i) {
        return i >= 0 && i < list.count ? finder.results[i].split("\t") : null
    }
    function act(i, how) {
        var r = row(i)
        if (!r)
            return
        if (how === "open")
            finder.open(r[3])
        else if (how === "reveal")
            finder.reveal(r[3])
        else
            finder.copy(r[3])
    }

    // Closing the window keeps the app in the tray.
    onClosing: function(close) {
        if (!quitting && tray.available) {
            close.accepted = false
            win.hide()
        }
    }

    Finder {
        id: finder
        onToggleRequested: win.toggle()
        onResultsChanged: list.currentIndex = list.count > 0 ? 0 : -1
    }

    Component.onCompleted: {
        finder.listen()
        finder.search("", false, "")
        console.log("ffind-tray: started, tray available: " + tray.available)
        if (selfTest !== "") {
            win.show()
            queryField.text = finder.env("FFIND_TRAY_SELFTEST_QUERY")
            shot.start()
        } else if (!startHidden || !tray.available) {
            toggle()
        }
    }

    Platform.SystemTrayIcon {
        id: tray
        visible: true
        icon.source: "qrc:/ffind/ffind.svg"
        tooltip: "ffind: search every file name"
        onActivated: function(reason) {
            if (reason !== Platform.SystemTrayIcon.Context)
                win.toggle()
        }
        menu: Platform.Menu {
            Platform.MenuItem {
                text: qsTr("Search files…")
                onTriggered: win.toggle()
            }
            Platform.MenuSeparator {}
            Platform.MenuItem {
                text: qsTr("Quit")
                onTriggered: {
                    win.quitting = true
                    Qt.quit()
                }
            }
        }
    }

    // Search as you type, without starting a process per keystroke.
    Timer {
        id: debounce
        interval: 120
        onTriggered: win.runSearch()
    }

    // Self-test: save a picture of the window once results are in, then quit.
    Timer {
        id: shot
        interval: 2500
        onTriggered: {
            console.log("selftest: " + list.count + " rows, status: " + finder.status)
            var ok = page.grabToImage(function(img) {
                img.saveToFile(win.selfTest)
                win.quitting = true
                Qt.quit()
            })
            if (!ok) {
                console.log("selftest: could not grab the window")
                win.quitting = true
                Qt.quit()
            }
        }
    }

    Shortcut {
        sequence: "Esc"
        onActivated: tray.available ? win.hide() : win.close()
    }
    Shortcut {
        sequence: "Ctrl+Q"
        onActivated: {
            win.quitting = true
            Qt.quit()
        }
    }

    Pane {
        id: page
        anchors.fill: parent
        padding: 10

    ColumnLayout {
        anchors.fill: parent
        spacing: 8

        RowLayout {
            Layout.fillWidth: true
            spacing: 8

            TextField {
                id: queryField
                Layout.fillWidth: true
                font.pointSize: 13
                placeholderText: qsTr("Search file names…   e.g.  invoice   *.pdf   src/**/*.rs")
                selectByMouse: true
                onTextChanged: debounce.restart()
                Keys.onDownPressed: list.incrementCurrentIndex()
                Keys.onUpPressed: list.decrementCurrentIndex()
                Keys.onPressed: function(e) {
                    if (e.key === Qt.Key_PageDown) {
                        list.currentIndex = Math.min(list.count - 1, list.currentIndex + 10)
                        e.accepted = true
                    } else if (e.key === Qt.Key_PageUp) {
                        list.currentIndex = Math.max(0, list.currentIndex - 10)
                        e.accepted = true
                    } else if ((e.key === Qt.Key_Return || e.key === Qt.Key_Enter)) {
                        win.act(list.currentIndex, (e.modifiers & Qt.ControlModifier) ? "reveal" : "open")
                        e.accepted = true
                    } else if (e.key === Qt.Key_C && (e.modifiers & Qt.ControlModifier) && queryField.selectedText === "") {
                        win.act(list.currentIndex, "copy")
                        e.accepted = true
                    }
                }
            }
            ComboBox {
                id: kindBox
                model: [qsTr("Everything"), qsTr("Files"), qsTr("Folders")]
                onActivated: win.runSearch()
            }
            CheckBox {
                id: caseBox
                text: qsTr("Match case")
                onToggled: win.runSearch()
            }
        }

        Frame {
            Layout.fillWidth: true
            Layout.fillHeight: true
            padding: 1

            ListView {
                id: list
                anchors.fill: parent
                clip: true
                model: finder.results
                boundsBehavior: Flickable.StopAtBounds
                highlightMoveDuration: 0
                ScrollBar.vertical: ScrollBar {}

                delegate: ItemDelegate {
                    id: item
                    required property int index
                    required property string modelData
                    readonly property var f: modelData.split("\t")
                    readonly property string path: f[3]
                    readonly property int cut: path.lastIndexOf("/")
                    width: ListView.view.width
                    height: 44
                    highlighted: ListView.isCurrentItem
                    onClicked: list.currentIndex = index
                    onDoubleClicked: win.act(index, "open")

                    contentItem: RowLayout {
                        spacing: 10
                        Label {
                            text: item.f[0] === "d" ? "📁" : item.f[0] === "l" ? "🔗" : "📄"
                            font.pointSize: 14
                            Layout.preferredWidth: 26
                            horizontalAlignment: Text.AlignHCenter
                        }
                        ColumnLayout {
                            Layout.fillWidth: true
                            spacing: 0
                            Label {
                                Layout.fillWidth: true
                                text: item.path.substring(item.cut + 1)
                                font.bold: true
                                elide: Text.ElideMiddle
                                textFormat: Text.PlainText
                            }
                            Label {
                                Layout.fillWidth: true
                                text: item.cut > 0 ? item.path.substring(0, item.cut) : "/"
                                opacity: 0.65
                                font.pointSize: 9
                                elide: Text.ElideMiddle
                                textFormat: Text.PlainText
                            }
                        }
                        Label {
                            text: item.f[0] === "d" || item.f[1] === "-" ? "" : item.f[1]
                            opacity: 0.8
                            horizontalAlignment: Text.AlignRight
                            Layout.preferredWidth: 56
                        }
                        Label {
                            text: item.f[2] === "-" ? "" : item.f[2]
                            opacity: 0.65
                            Layout.preferredWidth: 118
                        }
                    }

                    TapHandler {
                        acceptedButtons: Qt.RightButton
                        onTapped: {
                            list.currentIndex = item.index
                            rowMenu.popup()
                        }
                    }
                }

                Label {
                    anchors.centerIn: parent
                    visible: list.count === 0
                    opacity: 0.6
                    text: finder.status
                    wrapMode: Text.WordWrap
                    width: parent.width - 40
                    horizontalAlignment: Text.AlignHCenter
                }
            }
        }

        RowLayout {
            Layout.fillWidth: true
            BusyIndicator {
                running: finder.busy
                visible: finder.busy
                Layout.preferredHeight: 18
                Layout.preferredWidth: 18
            }
            Label {
                Layout.fillWidth: true
                text: list.count > 0 ? finder.status : ""
                opacity: 0.75
                elide: Text.ElideRight
            }
            Label {
                opacity: 0.55
                font.pointSize: 9
                text: qsTr("Enter: open   Ctrl+Enter: show in folder   Ctrl+C: copy path   Esc: hide")
            }
        }
    }

    }

    Menu {
        id: rowMenu
        MenuItem {
            text: qsTr("Open")
            onTriggered: win.act(list.currentIndex, "open")
        }
        MenuItem {
            text: qsTr("Show in folder")
            onTriggered: win.act(list.currentIndex, "reveal")
        }
        MenuItem {
            text: qsTr("Copy path")
            onTriggered: win.act(list.currentIndex, "copy")
        }
    }
}
