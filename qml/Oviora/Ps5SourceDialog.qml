// ps5 dialog: source/settings logic is owned by this component. Laid out as the settings page: a
// Bricolage title, sentence-case section headings, 15 px row labels with a quiet 13 px line under them.
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts

DialogLayer {
    id: ps5Dialog
    objectName: "ps5-dialog"
    key: "ps5"
    glyph: "gamepad"
    title: qsTr("PS5 yayını")
    sub: qsTr("Ev ağında doğrudan bağlantı; eşleştirme bilgileri bu bilgisayarda şifreli saklanır")
    dialogWidth: 720
    readonly property string labelStop: qsTr("Bağlantıyı kes")
    readonly property string labelCancel: qsTr("Vazgeç")
    readonly property string labelApply: qsTr("Uygula ve yeniden bağlan")
    readonly property string labelPlay: qsTr("Oyna")
    actions: [
        { label: oviora.ps5.active ? labelStop : labelCancel },
        { label: oviora.ps5.active ? labelApply : labelPlay, primary: true }
    ]
    onActionTriggered: label => {
        if (label === labelStop) { oviora.ps5Cancel(); return }
        if (label === labelCancel) { if (oviora.ps5.busy) oviora.ps5Cancel(); else dialogHost.close(); return }
        if (oviora.ps5Connect()) { dialogHost.close(); dialogHost.startPs5() }
    }
    Connections {
        target: dialogHost
        function onDialogChanged() { if (dialogHost.dialog === "ps5") oviora.ps5Load() }
    }
    readonly property var qualities: [{ id: "0", label: "720p · 30 fps" }, { id: "1", label: "720p · 60 fps" }, { id: "2", label: "1080p · 30 fps" }, { id: "3", label: "1080p · 60 fps" }]
    readonly property var bitrates: [5, 10, 15, 20, 30, 50, 80, 100].map((m, i) => ({ id: String(i), label: m + " Mbps" }))

    // A row at the settings-page size
    component Row: VRow {
        labelSize: Tema.bodySize
        labelColor: Tema.text
        hintSize: Tema.smallSize
        hintColor: Tema.muted
        Layout.topMargin: 4
        Layout.bottomMargin: 4
    }

    DialogSection { text: qsTr("Konsol") }
    DialogGroup {
        Row {
            visible: oviora.ps5Profiles.length > 0
            label: qsTr("Kayıtlı PS5")
            VSelect {
                objectName: "ps5-profile"
                implicitWidth: 220
                value: { const p = oviora.ps5Profiles.find(x => x.id === oviora.ps5.profile); return p ? p.label : qsTr("Seç") }
                options: oviora.ps5Profiles
                onPicked: id => oviora.ps5SelectProfile(id)
            }
        }
        Row {
            label: qsTr("PS5'in adresi")
            hint: qsTr("PS5'te Ayarlar › Ağ › Bağlantı Durumu; bulunamazsa IP adresini elle yaz")
            RowLayout {
                spacing: 8
                DialogTextField { objectName: "ps5-host"; implicitWidth: 172; placeholder: "192.168.1.x"; text: oviora.ps5.host || ""; onEdited: text => oviora.ps5Set("host", text) }
                VSpinner { visible: oviora.ps5.busy === true; Layout.alignment: Qt.AlignVCenter }
                VButton { text: qsTr("Ara"); ghost: true; enabled: !oviora.ps5.busy; onClicked: oviora.ps5Scan() }
                VButton { text: qsTr("Uyandır"); ghost: true; enabled: !oviora.ps5.busy && oviora.ps5.profile.length > 0; onClicked: oviora.ps5Wake() }
            }
        }
    }
    DialogSection { text: qsTr("Eşleştirme (ilk kez)") }
    DialogGroup {
        Row {
            label: qsTr("PSN hesap kimliği")
            hint: qsTr("\"Hesap kimliğini al\"a tıkla, açılan sayfadaki kimliği buraya kopyala. Sayısal kimlik ya da 8 baytlık Base64 olur; PSN kullanıcı adın değil.")
            hintBelow: true
            RowLayout {
                spacing: 8
                DialogTextField { objectName: "ps5-account-id"; implicitWidth: 240; text: oviora.ps5.account || ""; onEdited: text => oviora.ps5Set("account", text) }
                VButton { objectName: "ps5-account-lookup"; text: qsTr("Hesap kimliğini al"); ghost: true; onClicked: oviora.ps5OpenAccountChecker() }
            }
        }
        Row {
            label: qsTr("8 haneli eşleştirme kodu")
            hint: qsTr("PS5'te Ayarlar › Sistem › Uzaktan Oynatma › Cihazı Bağla")
            RowLayout {
                spacing: 8
                DialogTextField { id: pairPin; implicitWidth: 120; placeholder: "••••••••" }
                VButton { text: qsTr("Eşleştir ve kaydet"); enabled: !oviora.ps5.busy; onClicked: { oviora.ps5Pair(pairPin.text); pairPin.text = "" } }
            }
        }
        Row {
            label: qsTr("Eşleştirmeyi kaldır")
            hint: qsTr("Yalnız bu PS5'i bu bilgisayardan kaldırır; sonra yeniden eşleştirmen gerekir")
            VButton { text: qsTr("Kaldır"); ghost: true; enabled: !oviora.ps5.busy && oviora.ps5.profile.length > 0; onClicked: oviora.ps5Forget() }
        }
    }
    DialogSection { text: qsTr("Yayın (yeniden bağlanınca geçerli)") }
    DialogGroup {
        Row {
            label: qsTr("Çözünürlük ve kare hızı")
            VSelect { implicitWidth: 172; value: ps5Dialog.qualities[oviora.ps5.quality || 0].label; options: ps5Dialog.qualities; onPicked: id => oviora.ps5Set("quality", Number(id)) }
        }
        Row {
            label: qsTr("Kodlayıcı")
            hint: qsTr("HDR için PS5'in HDR görüntü vermesi ve Windows'ta HDR'nin açık olması gerekir")
            VSeg {
                options: [{ id: "0", label: "H.264" }, { id: "1", label: "H.265" }, { id: "2", label: "H.265 HDR" }]
                current: String(oviora.ps5.codec || 0)
                onPicked: id => oviora.ps5Set("codec", Number(id))
            }
        }
        Row {
            label: qsTr("İstenen bit hızı")
            hint: qsTr("PS5'ten istenen bant genişliği; PS5 bunu her zaman veremeyebilir")
            VSelect { implicitWidth: 132; value: ps5Dialog.bitrates[oviora.ps5.bitrate || 0].label; options: ps5Dialog.bitrates; onPicked: id => oviora.ps5Set("bitrate", Number(id)) }
        }
        Row {
            label: qsTr("Görüntüyü çözme")
            hint: qsTr("Otomatik çoğu bilgisayarda doğru seçimdir; donanım ekran kartını, yazılım işlemciyi kullanır")
            VSeg {
                options: [{ id: "0", label: qsTr("Otomatik") }, { id: "1", label: qsTr("Yazılım (işlemci)") }, { id: "2", label: qsTr("Donanım (ekran kartı)") }]
                current: String(oviora.ps5.decode || 0)
                onPicked: id => oviora.ps5Set("decode", Number(id))
            }
        }
        Row {
            label: qsTr("Renk örnekleme")
            hint: qsTr("İnce: renkleri daha keskin geri kurar, ekran kartını biraz daha çalıştırır")
            VSeg {
                options: [{ id: "0", label: qsTr("Uyumlu") }, { id: "1", label: qsTr("İnce") }]
                current: String(oviora.ps5.sampling === undefined ? 1 : oviora.ps5.sampling)
                onPicked: id => oviora.ps5Set("sampling", Number(id))
            }
        }
        Row {
            label: qsTr("Yalnız izleme")
            hint: qsTr("Bu bilgisayardaki kumandanın tuşları PS5'e gitmez")
            VSwitch { checked: oviora.ps5.viewOnly === true; onToggled: checked => oviora.ps5Set("viewOnly", checked) }
        }
        Row {
            label: qsTr("Hareket sensörü")
            hint: oviora.ps5.controller ? (oviora.ps5.gyro ? qsTr("Kumandada hareket sensörü var") : qsTr("Kumandada hareket sensörü yok")) : qsTr("Yayın açıkken ve kumanda bağlıyken ayarlanabilir")
            VButton { text: oviora.ps5.calibrating ? qsTr("Ayarlanıyor…") : qsTr("Ayarla"); ghost: true; onClicked: oviora.ps5Calibrate() }
        }
    }
    DialogSection { text: qsTr("Oturum açma PIN'i") }
    DialogGroup {
        Row {
            label: qsTr("PS5 isteyince yaz")
            hint: qsTr("8 haneli eşleştirme kodu değil, PS5 kullanıcının PIN'i")
            RowLayout {
                spacing: 8
                DialogTextField { id: loginPin; implicitWidth: 120 }
                VButton { text: qsTr("Gönder"); ghost: true; onClicked: { oviora.ps5SendLoginPin(loginPin.text); loginPin.text = "" } }
            }
        }
    }
    DialogNote { visible: (oviora.ps5.status || "").length > 0; text: (oviora.ps5.busy ? qsTr("Sürüyor · ") : "") + (oviora.ps5.status || "") }
}
