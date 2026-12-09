// The prototype's token names, kept so the older panels (Pro, dialogs, menus) still read them,
// but every value now comes from Tema.qml: one ink ramp, one accent, one type scale, one easing.
// unslop pass (3 Aralık 2026): the glow tones, the overshooting spring curves, the backdrop
// strength and the half-pixel sizes are gone. New code uses Tema directly.
pragma Singleton
import QtQuick

QtObject {
    // --- surfaces ---------------------------------------------------------
    readonly property color card: Tema.surface
    readonly property color card2: Tema.surface2
    readonly property color card3: Tema.line
    readonly property color popover: Tema.surface2
    readonly property color dialog: Tema.surface
    readonly property color stroke: Tema.line
    readonly property color stroke2: Tema.lineStrong
    readonly property color bgOuter: Tema.bg
    readonly property color bgMid: Tema.bg
    readonly property color bgInner: Tema.bg
    readonly property color videoBlack: "#000000"

    // --- text: primary, secondary, muted ------------------------------------
    readonly property color t1: Tema.text
    readonly property color t2: Tema.muted
    readonly property color t3: Tema.faint

    // --- accent and state -------------------------------------------------
    property string accentName: "purple"
    readonly property bool accentWhite: accentName === "white"
    readonly property color accent: accentWhite ? "#F3F3F5" : Tema.accent
    readonly property color accentInk: accentWhite ? "#0B0B0E" : Tema.inkOnAccent
    readonly property color accentSoft: accentWhite ? Qt.rgba(1, 1, 1, 0.1) : Tema.accentSoft
    readonly property color ok: Tema.ok
    readonly property color warn: Tema.warm
    readonly property color err: Tema.danger
    readonly property color exp: Tema.accentText
    readonly property color expSoft: Qt.rgba(0.718, 0.608, 1.0, 0.14)
    // A quiet tinted surface for a warning note (was warnGlow)
    readonly property color warnSoft: Qt.rgba(1, 0.722, 0.42, 0.10)

    // --- geometry: window 8, control 8, card 12 ----------------------------
    // The video surface is never rounded: rounding crops the picture.
    readonly property int rWindow: 8
    readonly property int rCard: 12
    readonly property int rCtl: Tema.radiusControl

    // --- motion -------------------------------------------------------------
    // Reduced motion: every duration in the app goes through d(), so one flag covers all of
    // them; endless animations also stop on it. Main.qml binds it to the saved setting or the
    // --reduced-motion switch.
    // One easing for everything: a soft ease-out, cubic-bezier(.2,.8,.2,1), no overshoot.
    // easing.bezierCurve takes whole cubic segments of six numbers ending at (1, 1).
    property bool reduced: false
    function d(ms) { return reduced ? 0 : ms }

    // Kış modu (Genel → Görünüm): `winter` is the setting as it applies today, snowMenus whether
    // the menus snow now (off during a stream and under reduced motion). Main.qml binds both.
    property bool winter: false
    property bool snowMenus: false
    // The season the setting follows until it is chosen: 1 December to the end of February
    function winterSeason() { const m = new Date().getMonth(); return m === 11 || m <= 1 }

    readonly property int durFast: 150
    readonly property int durNormal: 220
    readonly property int durSlow: 240
    readonly property var easeOut: Tema.easeOut

    // --- type ---------------------------------------------------------------
    // Figtree is variable: Qt 6.8.3 can map font.weight 600 to a thin instance, so every
    // DemiBold also sets the wght axis directly.
    property FontLoader figtree: FontLoader { source: "fonts/Figtree.ttf" }
    readonly property string fontUi: "Figtree"
    readonly property var axesDemiBold: ({ "wght": 600 })
    readonly property var axesMedium: ({ "wght": 500 })
    readonly property string fontMono: "Consolas"
    // On Tema's scale (12 / 13 / 15 / 17 / 24); no half pixels
    readonly property int fsEyebrow: 12
    readonly property int fsSmall: 12
    readonly property int fsBody: 13
    readonly property int fsH3: 15
    readonly property int fsH2: 17
    readonly property int fsH1: 24

    // --- component metrics (4 px grid) -------------------------------------
    readonly property int ctlHeight: 32
    readonly property int rowMinHeight: 40
    readonly property int switchWidth: 36
    readonly property int switchHeight: 20
    readonly property int switchKnob: 14
    readonly property int sliderKnob: 14
    readonly property int tagHeight: 20
    readonly property int dialogWidth: 640
    readonly property int popoverMinWidth: 220
}
