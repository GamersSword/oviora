#pragma once
namespace oviora::engine {
// Ambient bars: 0..100 % strength of the picture's blurred edge in the letter/pillar boxes (0 = black bars, the default)
// The light spreads from the picture outwards when it goes on and draws back when it goes off; `fadeOnly` (less motion):
// it only gets brighter and darker.
void setAmbientBars(int percent, bool fadeOnly = false);
}
