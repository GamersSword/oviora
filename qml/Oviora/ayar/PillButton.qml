import QtQuick
import QtQuick.Controls
import QtQuick.Templates as T
import "FocusNav.js" as Nav
import Oviora

// The settings button (the name stays from the pill days; corners now follow the control radius).
// kind: "primary" (the one violet fill of a screen), "secondary" (surface with a hairline), "danger"
// (hairline, red text), "quiet" (text only), "selected" (a chosen chip: a soft accent step)
T.AbstractButton {
    id: control
    property string kind: "secondary"
    property bool compact: false
    property bool navUpDown: true

    focusPolicy: Qt.StrongFocus
    hoverEnabled: true
    implicitHeight: compact ? 36 : 40
    implicitWidth: Math.max(implicitHeight, label.implicitWidth + (compact ? 24 : 32))
    opacity: enabled ? 1 : 0.4

    Keys.onPressed: (event) => {
        if (control.navUpDown && Nav.handleUpDown(control, event))
            return;
        if (event.key === Qt.Key_Return || event.key === Qt.Key_Enter) {
            control.clicked();
            event.accepted = true;
        }
    }

    background: Rectangle {
        radius: Tema.radiusControl
        color: {
            switch (control.kind) {
            case "primary": return control.down ? Tema.accentDown : (control.hovered ? Tema.accentHover : Tema.accent);
            case "selected": return Tema.accentSoft;
            case "quiet": return control.down ? Tema.line : (control.hovered ? Tema.surface2 : "transparent");
            default: return control.down ? Tema.line : (control.hovered ? Tema.surface2 : Tema.surface);
            }
        }
        border.width: control.kind === "primary" || control.kind === "quiet" ? 0 : 1
        border.color: control.kind === "danger" ? Tema.soft(Tema.danger, control.hovered ? 0.6 : 0.35)
                    : control.kind === "selected" ? Tema.accent
                    : (control.hovered ? Tema.lineStrong : Tema.line)
        Behavior on color { ColorAnimation { duration: Theme.d(Tema.fast) } }
        // keyboard focus
        Rectangle {
            anchors {
                fill: parent
                margins: -4
            }
            radius: Tema.radiusControl + 4
            color: "transparent"
            border.width: 2
            border.color: Tema.accent
            visible: control.visualFocus
        }
    }
    contentItem: Label {
        textFormat: Text.PlainText
        id: label
        text: control.text
        horizontalAlignment: Text.AlignHCenter
        verticalAlignment: Text.AlignVCenter
        font.family: Tema.body
        font.pixelSize: control.compact ? Tema.smallSize : Tema.bodySize
        font.weight: Font.Medium
        font.variableAxes: Tema.mediumAxes
        color: {
            switch (control.kind) {
            case "primary": return Tema.inkOnAccent;
            case "danger": return Tema.danger;
            case "quiet": return control.hovered ? Tema.text : Tema.accentText;
            default: return Tema.text;
            }
        }
    }
}
