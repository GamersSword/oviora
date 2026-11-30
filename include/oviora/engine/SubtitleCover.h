#pragma once
namespace oviora::engine {
// Translated subtitles: up to 4 rows of the game's own subtitle (normalized frame x0,y0,x1,y1 each) that the present pass
// fills from the picture around them, every frame. count 0: none.
void setSubtitleCover(const float* rects,int count);
}
