// c++ -std=c++17 -O2 tests/flow_plot.cpp -o /tmp/kura-plot-test && /tmp/kura-plot-test
#include "../firmware/cyd-node/flow_plot.hpp"
#include <cassert>
#include <deque>
#include <vector>

int main() {
    constexpr int width = FlowPlot::width, height = FlowPlot::height;
    constexpr uint16_t colors[] = {0xfd26, 0xbdf7, 0x6e12, 0x741e};
    const FlowPlot::Point empty{255, 255, 255, 255};
    FlowPlot plot;
    plot.clear();
    std::deque<FlowPlot::Point> history(width+1, empty);
    std::vector<uint16_t> screen(width*height, 0xdead);
    size_t sent = 0;
    auto push = [&](int x, int y, int w, int h, uint16_t *src) {
        assert(x >= 0 && y >= 0 && w > 0 && h > 0 && x+w <= width && y+h <= height);
        sent += w*h;
        for (int row=0; row<h; ++row)
            std::copy_n(src+row*w, w, screen.begin()+(y+row)*width+x);
    };
    // An independent full repaint, including invalid time slots after a missed frame.
    for (int frame=0; frame<2*width+17; ++frame) {
        unsigned shift = frame%51 == 27 ? 5 : 1;
        bool bridge = frame%37 == 17;
        if (bridge) shift = 2 + frame%3;
        if (frame == 2*width) { shift = width+9; bridge = false; }
        if (frame == width) {
            plot.invalidate();
            std::fill(screen.begin(),screen.end(),0xabcd);
        }
        FlowPlot::Point next;
        for (int k=0; k<FlowPlot::channels; ++k)
            next[k] = (frame/(k+2) + (frame/29)%7*11) % height;
        const auto last = history.back();
        for (unsigned step=0; step<shift; ++step) {
            history.pop_front();
            auto sample = empty;
            if (step+1==shift) sample=next;
            else if (bridge) {
                for (int k=0; k<FlowPlot::channels; ++k) {
                    if (last[k] != 255)
                        sample[k] = (last[k]*(shift-step-1)+next[k]*(step+1)+shift/2)/shift;
                }
            }
            history.push_back(sample);
        }
        sent = 0;
        plot.advance(next,shift,colors,push,0x2124,bridge);
        assert(sent <= width*height);
        for (int x=0; x<width; ++x) {
            for (int y=0; y<height; ++y) {
                uint16_t pixel = y%(FlowPlot::group_height/2) ? 0 : 0x2124;
                for (int k=0; k<FlowPlot::channels; ++k) {
                    int b = history[x+1][k], a = history[x][k];
                    if (b==255) continue;
                    if (a==255) a=b;
                    if (y>=std::min(a,b) && y<=std::max(a,b)) pixel=colors[k];
                }
                assert(screen[y*width+x] == pixel);
            }
        }
    }
    // Flat, fully populated curves should require no LCD pixel writes.
    for (int i=0;i<=width+1;++i) {
        sent = 0;
        plot.advance({10,20,30,40},1,colors,push);
    }
    assert(sent==0);
}
