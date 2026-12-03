pragma Singleton
import QtQuick

// Oviora's look in one place (tasarim/OVIORA_TASARIM.md, "Mürekkep moru"; unslop pass, 3 Aralık 2026).
// Every screen takes its colours, faces, sizes, corners and motion from here; nothing else should
// name a hex value or a font. Theme.qml (the old prototype tokens) now reads its values from here.
QtObject {
    // ── Colours: one ink ramp, one action colour, amber only for "PS5 resting" ──
    readonly property color bg: "#0E0D12"          // window / page
    readonly property color surface: "#15141B"     // panels, menus, dialogs, console rows
    readonly property color surface2: "#1C1A24"    // hover, pressed, inputs, the active row
    readonly property color line: "#23212D"        // separators, borders
    readonly property color lineStrong: "#353142"  // borders that must show on a surface, scroll thumbs
    readonly property color text: "#F1EEF6"
    readonly property color muted: "#A29DB0"       // secondary text
    readonly property color faint: "#878196"       // meta, captions, disabled
    readonly property color accent: "#7B5CFF"      // the one action colour
    readonly property color accentHover: "#8C71FF"
    readonly property color accentDown: "#6A4AF0"
    readonly property color accentText: "#B79BFF"  // accent as small text on the dark ground
    readonly property color inkOnAccent: "#FFFFFF"
    readonly property color accentSoft: Qt.rgba(0x7B / 255, 0x5C / 255, 1, 0.16)
    readonly property color warm: "#FFB86B"        // logo arc; PS5 in rest mode
    readonly property color ok: "#6FDDA4"          // ready / free / online
    readonly property color danger: "#FF6B6B"
    readonly property color scrim: Qt.rgba(0x0E / 255, 0x0D / 255, 0x12 / 255, 0.78)

    function soft(c, a) { return Qt.rgba(c.r, c.g, c.b, a); }

    // ── Light bar (the signature): the 4 px strip on the left of a PS5 row, and only there ──
    // "on": white, the PS5 is on and free; "rest": amber, in rest mode; "playing": violet, someone
    // plays (a slow 2.4 s pulse, still under reduced motion); anything else: grey, not playable now
    readonly property int lightBarWidth: 4
    readonly property int lightBarPulse: 2400
    function lightColor(state) {
        return state === "on" ? "#FFFFFF" : state === "rest" ? warm : state === "playing" ? accent : soft(faint, 0.6);
    }

    // ── Type: Bricolage Grotesque 600 for headings, Figtree 400/500 for the rest ──
    property FontLoader displayFont: FontLoader { source: "fonts/BricolageGrotesque.ttf" }
    property FontLoader bodyFont: FontLoader { source: "fonts/Figtree.ttf" }
    readonly property string display: "Bricolage Grotesque"   // headings, the word mark
    readonly property string body: "Figtree"                  // everything else
    // Both faces are variable: the weight goes to the wght axis directly (Qt can pick a thin instance
    // for font.weight alone)
    readonly property int headingWeight: Font.DemiBold
    readonly property var headingAxes: ({ "wght": 600 })
    readonly property var mediumAxes: ({ "wght": 500 })

    // One size scale: 32 / 24 / 20 / 17 / 15 / 13, and 12 for meta
    readonly property int titleSize: 32       // page title (Konsollarım, Ayarlar sayfaları)
    readonly property int sectionSize: 24     // dialog title, settings group
    readonly property int headSize: 20        // small heading, sheet title
    readonly property int leadSize: 17        // console name, lead text
    readonly property int bodySize: 15
    readonly property int smallSize: 13
    readonly property int metaSize: 12
    readonly property int labelSize: 13       // quiet section labels (sentence case, muted)

    // ── Shape: controls 8, cards 10-12, panels 14; the pill only for small badges ──
    readonly property int radiusControl: 8
    readonly property int radiusInput: 8
    readonly property int radiusCard: 10
    readonly property int radiusPanel: 14

    // ── Motion: one soft ease-out, short durations, no overshoot ──
    readonly property var easeOut: [0.2, 0.8, 0.2, 1.0, 1.0, 1.0]
    readonly property int fast: 150
    readonly property int fade: 160
    readonly property int enter: 220
}
