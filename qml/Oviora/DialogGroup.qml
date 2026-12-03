// Shared dialog presentation; extracted without changing geometry or motion.
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts

// The rows of a dialog section: flat, as on the settings page (no box around them)
VGroup {
    Layout.fillWidth: true
    color: "transparent"
    border.width: 0
    inset: 0
}
