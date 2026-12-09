// Kış modu: snow crystals falling behind the menus (home, settings, the connecting screen), the same
// look as the website's (yakamoz/varlik/kis.js). It sits on a page's own background, under every
// control, and is made only while `active`: the pages pass false while they are hidden, Main.qml's
// Theme.snowMenus is false during a stream, under reduced motion and when the setting is off.
// Nothing then exists to draw or animate.
//
// The crystals are the website's sprites, rendered once from its code and shipped in kar/ (128 px):
// 16 sharp ones (fern-like dendrites, sectored and hexagonal plates, bold stellars; icy white to
// pale blue with a faint blue glow), 9 softened bold ones for the far layer (depth of field) and
// 10 heavily blurred ones for the few big out-of-focus flakes in front. Each flake falls, sways,
// turns slowly in its plane and tumbles (one axis 0.35..1, like |cos(tilt)|), catching the light
// for a moment when it faces the viewer. Fall, sway and spin are Animators on the render thread,
// the tumble one C++ animation per flake; a light wind moves the whole field slowly left and right.
// The only script is a reseed when a flake leaves the bottom.
import QtQuick

Item {
    id: snow
    property bool active: false
    clip: true
    // Under the content and never in its way
    enabled: false

    // Flakes for the area (the website's numbers), settled after a resize so dragging the window
    // does not rebuild them
    property int count: 0
    readonly property int nFar: Math.round(count * 0.46)
    readonly property int nMid: Math.round(count * 0.34)
    readonly property int nBig: 4
    function recount() { count = Math.max(24, Math.min(110, Math.round(width * height / 12500))) }
    onWidthChanged: recountTimer.restart()
    onHeightChanged: recountTimer.restart()
    Component.onCompleted: recount()
    Timer { id: recountTimer; interval: 300; onTriggered: snow.recount() }

    visible: active && count > 0 && width > 0 && height > 0

    function rand(a, b) { return a + Math.random() * (b - a) }
    function sprite(set, n) { return "kar/" + set + String(1 + Math.floor(Math.random() * n)).padStart(2, "0") + ".png" }

    // Light wind: the field drifts slowly between left and right
    Item {
        id: field
        width: snow.width + 80
        height: snow.height
        x: -40
        SequentialAnimation on x {
            running: snow.visible
            loops: Animation.Infinite
            XAnimator { from: -40; to: -12; duration: 21000; easing.type: Easing.InOutSine }
            XAnimator { from: -12; to: -68; duration: 42000; easing.type: Easing.InOutSine }
            XAnimator { from: -68; to: -40; duration: 21000; easing.type: Easing.InOutSine }
        }

        Repeater {
            model: snow.visible ? snow.count + snow.nBig : 0
            delegate: Item {
                id: flake
                required property int index
                // Far, middle, near; the last few are the big out-of-focus ones in front
                readonly property int depth: index < snow.nFar ? 0 : index < snow.nFar + snow.nMid ? 1 : index < snow.count ? 2 : 3
                property real size: 8
                property real speed: 20          // px per second
                property real sway: 9
                property int swayMs: 6000        // half a sway
                property int spinMs: 40000
                property int tumbleMs: 3000      // a quarter turn of the tilt
                property real alpha: 0.5
                property real y0: 0
                readonly property real fallTo: snow.height + size + 30
                readonly property int fallMs: Math.max(1000, (fallTo - y0) / speed * 1000)

                width: size
                height: size
                z: depth

                function seed(first) {
                    if (depth === 0) { size = snow.rand(6, 9); speed = snow.rand(13, 22); alpha = snow.rand(0.28, 0.45); sway = 9 * snow.rand(0.6, 1.2) }
                    else if (depth === 1) { size = snow.rand(9, 14); speed = snow.rand(22, 36); alpha = snow.rand(0.5, 0.75); sway = 15 * snow.rand(0.6, 1.2) }
                    else if (depth === 2) { size = snow.rand(15, 24); speed = snow.rand(34, 52); alpha = snow.rand(0.7, 0.95); sway = 22 * snow.rand(0.6, 1.2) }
                    else { size = snow.rand(44, 70); speed = snow.rand(60, 85); alpha = snow.rand(0.12, 0.2); sway = snow.rand(24, 40) }
                    crystal.source = depth === 0 ? snow.sprite("uzak", 9) : depth === 3 ? snow.sprite("on", 10) : snow.sprite("keskin", 16)
                    // sin(t * freq): half a period is pi / freq
                    swayMs = Math.PI / (depth === 3 ? snow.rand(0.12, 0.25) : snow.rand(0.25, 0.7)) * 1000
                    // The website's spin (rand(-0.18, 0.18) turns at 0.3), at most two minutes a turn
                    const turn = snow.rand(-0.18, 0.18) * 0.3
                    spinMs = Math.min(120000, 1000 / Math.max(0.0083, Math.abs(turn))) * (turn < 0 ? -1 : 1)
                    tumbleMs = Math.PI / 2 / snow.rand(0.25, 0.8) * 1000
                    y0 = first ? Math.random() * snow.height : -size
                    x = Math.random() * field.width
                    y = y0
                }

                Item {
                    width: parent.width
                    height: parent.height
                    // Side to side, on its own period so the flakes do not move in step
                    SequentialAnimation on x {
                        loops: Animation.Infinite
                        XAnimator { from: -flake.sway; to: flake.sway; duration: flake.swayMs; easing.type: Easing.InOutSine }
                        XAnimator { from: flake.sway; to: -flake.sway; duration: flake.swayMs; easing.type: Easing.InOutSine }
                    }

                    Image {
                        id: crystal
                        anchors.fill: parent
                        sourceSize: Qt.size(128, 128)
                        smooth: true
                        mipmap: true
                        opacity: flake.alpha
                        // Tumbling: narrower on one axis of the crystal's own plane, then the turn
                        transform: Scale { id: tumble; origin.x: crystal.width / 2; origin.y: crystal.height / 2; xScale: 1 }
                        RotationAnimator on rotation {
                            id: spin
                            from: Math.random() * 360
                            to: spin.from + (flake.spinMs > 0 ? 360 : -360)
                            duration: Math.abs(flake.spinMs)
                            loops: Animation.Infinite
                        }
                    }
                }

                // |cos(tilt)| from face-on to edge-on and back; the ice glints when it faces the viewer
                SequentialAnimation {
                    id: tumbling
                    loops: Animation.Infinite
                    ParallelAnimation {
                        NumberAnimation { target: tumble; property: "xScale"; from: 1; to: 0.35; duration: flake.tumbleMs; easing.type: Easing.InSine }
                        NumberAnimation { target: crystal; property: "opacity"; from: Math.min(1, flake.alpha * 1.2); to: flake.alpha * 0.85; duration: flake.tumbleMs; easing.type: Easing.OutExpo }
                    }
                    ParallelAnimation {
                        NumberAnimation { target: tumble; property: "xScale"; from: 0.35; to: 1; duration: flake.tumbleMs; easing.type: Easing.OutSine }
                        NumberAnimation { target: crystal; property: "opacity"; from: flake.alpha * 0.85; to: Math.min(1, flake.alpha * 1.2); duration: flake.tumbleMs; easing.type: Easing.InExpo }
                    }
                }
                // Each flake starts its tumble at its own moment, so they do not all glint at once
                Timer { interval: Math.random() * 4000; running: true; onTriggered: tumbling.start() }

                YAnimator {
                    id: fall
                    target: flake
                    from: flake.y0
                    to: flake.fallTo
                    duration: flake.fallMs
                    onFinished: { flake.seed(false); fall.start() }
                }

                Component.onCompleted: { seed(true); fall.start() }
            }
        }
    }
}
