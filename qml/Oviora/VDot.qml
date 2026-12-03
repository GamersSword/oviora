import QtQuick
// A small status dot: its colour is the state. No glow ring and no pulse (unslop): a dot that
// is not live does not move.
Rectangle {
    id: dot
    property bool warn: false
    property bool err: false
    property bool off: false
    width: 8; height: 8; radius: 4
    color: err ? Theme.err : warn ? Theme.warn : off ? Theme.t3 : Theme.ok
}
