import QtQuick
import QtQuick.Layouts
import QtQuick.Controls
import Oviora

// About the app: the Oviora mark and word mark with the version and how updates come, then who
// makes it (Arfep's word mark, light version, quiet) and the license note
SettingsCard {
    id: card
    property string updateText: ""

    title: qsTr("Hakkında")

    RowLayout {
        Layout.fillWidth: true
        Layout.topMargin: 8
        spacing: 20

        OvioraMark {
            Layout.alignment: Qt.AlignTop
            Layout.preferredWidth: 48
            Layout.preferredHeight: 48
        }

        ColumnLayout {
            Layout.fillWidth: true
            spacing: 4
            Label {
                textFormat: Text.PlainText
                text: "Oviora"
                font.family: Tema.display
                font.pixelSize: 24
                font.weight: Font.DemiBold
                color: Tema.text
                font.variableAxes: Tema.headingAxes
            }
            Label {
                textFormat: Text.PlainText
                Layout.fillWidth: true
                text: qsTr("Sürüm %1").arg(platform.installedVersion || Qt.application.version)
                wrapMode: Text.WordWrap
                font.family: Tema.body
                font.pixelSize: Tema.smallSize
                color: Tema.muted
            }
            Label {
                textFormat: Text.PlainText
                Layout.fillWidth: true
                visible: card.updateText.length > 0
                text: card.updateText
                wrapMode: Text.WordWrap
                font.family: Tema.body
                font.pixelSize: Tema.smallSize
                color: Tema.muted
            }
        }
    }

    // Support on Discord: people who use Oviora and the team answer there
    RowLayout {
        Layout.fillWidth: true
        Layout.topMargin: 20
        spacing: 16
        Label {
            textFormat: Text.PlainText
            Layout.fillWidth: true
            text: qsTr("Bir sorun mu var? Discord sunucumuzda sor; Oviora kullananlar ve biz oradayız.")
            wrapMode: Text.WordWrap
            font.family: Tema.body
            font.pixelSize: Tema.smallSize
            color: Tema.muted
        }
        PillButton {
            objectName: "about-discord"
            compact: true
            text: qsTr("Discord'da destek al")
            onClicked: Qt.openUrlExternally("https://discord.gg/XRPXMCqCqe")
        }
    }

    RowLayout {
        Layout.fillWidth: true
        Layout.topMargin: 24
        Layout.bottomMargin: 8
        spacing: 16
        Label {
            textFormat: Text.PlainText
            text: qsTr("Geliştirici")
            font.family: Tema.body
            font.pixelSize: Tema.smallSize
            color: Tema.faint
        }
        Image {
            Layout.preferredWidth: 64
            Layout.preferredHeight: 24
            source: "arfep-lettermark-light.svg"
            sourceSize: Qt.size(128, 48)
            fillMode: Image.PreserveAspectFit
            smooth: true
            opacity: 0.7
        }
        Item { Layout.fillWidth: true }
    }
    Label {
        textFormat: Text.PlainText
        Layout.fillWidth: true
        Layout.bottomMargin: 8
        text: qsTr("Açık kaynaklı bir uzaktan oynatma projesi üzerine kurulmuştur. GNU Affero Genel Kamu Lisansı sürüm 3 ile dağıtılan özgür yazılımdır; hiçbir garanti verilmez.")
        wrapMode: Text.WordWrap
        font.family: Tema.body
        font.pixelSize: Tema.smallSize
        lineHeight: 1.3
        color: Tema.faint
    }
    // The interface review method's credit (CC BY 4.0 asks for it)
    Label {
        Layout.fillWidth: true
        Layout.bottomMargin: 8
        textFormat: Text.StyledText
        linkColor: Tema.muted
        text: qsTr("Arayüz gözden geçirme yöntemi: <a href=\"https://github.com/heydamir/unslop\">unslop</a> — Damir Sokolovsky (@heydamir), CC BY 4.0")
        wrapMode: Text.WordWrap
        font.family: Tema.body
        font.pixelSize: Tema.smallSize
        lineHeight: 1.3
        color: Tema.faint
        onLinkActivated: (link) => Qt.openUrlExternally(link)
        MouseArea {
            anchors.fill: parent
            acceptedButtons: Qt.NoButton
            cursorShape: parent.hoveredLink.length ? Qt.PointingHandCursor : Qt.ArrowCursor
        }
    }
}
