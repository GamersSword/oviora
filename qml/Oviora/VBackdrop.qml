import QtQuick

// The window background: the flat ink ground (Tema.bg). The prototype's radial wash and its
// strength setting are gone (unslop: no colour washes behind content); the radius and the 1px
// stroke stay for windows that draw their own frame.
Rectangle {
    id: backdrop
    property color strokeColor: Tema.line
    radius: Theme.rWindow
    color: Tema.bg
    border.width: strokeColor.a > 0 ? 1 : 0
    border.color: strokeColor
}
