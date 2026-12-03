// The one scrollbar of the app: no track, a thin rounded thumb that shows while the list moves or the pointer is
// over it and fades out after; it widens a little under the pointer so it is easy to grab. The platform style
// drew a full-height dark track next to every list, even when nothing scrolled.
import QtQuick
import QtQuick.Controls.Basic as Basic

Basic.ScrollBar {
    id: bar
    // A wider gutter where the content sits flush against it (colour panel).
    property bool wide: false
    readonly property bool needed: size < 1
    readonly property bool shown: needed && (active || hovered || pressed || policy === Basic.ScrollBar.AlwaysOn)
    policy: Basic.ScrollBar.AsNeeded
    implicitWidth: wide ? 12 : 10
    implicitHeight: wide ? 12 : 10
    padding: hovered || pressed ? 1 : 2
    minimumSize: 0.08
    hoverEnabled: true
    // Nothing to scroll: no bar to hover or grab either
    enabled: needed
    contentItem: Rectangle {
        implicitWidth: 6
        implicitHeight: 6
        radius: Math.min(width, height) / 2
        color: bar.pressed ? Tema.muted : bar.hovered ? Tema.faint : Tema.lineStrong
        opacity: bar.shown ? 1 : 0
        Behavior on opacity { NumberAnimation { duration: bar.shown ? 120 : 400; easing.type: Easing.OutCubic } }
        Behavior on color { ColorAnimation { duration: 120 } }
    }
    background: Item {}
}
