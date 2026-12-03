// Shared dialog presentation; extracted without changing geometry or motion.
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts

Rectangle {
    property string text: ""
    Layout.fillWidth: true
    Layout.topMargin: 8
    implicitHeight: noteText.implicitHeight + 24
    radius: Tema.radiusControl
    color: Tema.surface2
    border.color: Tema.line
    Text {
        textFormat: Text.PlainText
        id: noteText
        anchors.fill: parent
        anchors.margins: 12
        text: parent.text
        color: Tema.muted
        font.family: Tema.body
        font.pixelSize: Tema.smallSize
        wrapMode: Text.WordWrap
    }
}
