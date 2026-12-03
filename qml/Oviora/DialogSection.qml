// Shared dialog presentation; extracted without changing geometry or motion.
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts

// A dialog section: a sentence-case heading (as the settings page groups), no tracked eyebrow
ColumnLayout {
    id: section
    property string text: ""
    Layout.fillWidth: true
    Layout.topMargin: 20
    Layout.bottomMargin: 4
    spacing: 8
    Text {
        textFormat: Text.PlainText
        Layout.fillWidth: true
        text: section.text
        color: Tema.text
        font.family: Tema.display
        font.pixelSize: Tema.leadSize
        font.weight: Font.DemiBold
        font.variableAxes: Tema.headingAxes
    }
    Rectangle {
        Layout.fillWidth: true
        implicitHeight: 1
        color: Tema.line
    }
}
