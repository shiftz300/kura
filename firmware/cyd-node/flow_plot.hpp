#pragma once
#include <algorithm>
#include <array>
#include <cstdint>
#include <cstring>

// Screen-space history. Column width-1 is always "now"; only changed tiles
// are submitted. The sink consumes a tightly packed RGB565 rectangle.
class FlowPlot {
public:
    static constexpr int width = 296, height = 64, group_height = height / 2;
    static constexpr uint8_t missing = 255;
    static constexpr int channels = 4;
    using Point = std::array<uint8_t,channels>;
    void clear() { history.fill({missing,missing,missing,missing}); repaint = true; }
    void invalidate() { repaint = true; }

    template<class Sink>
    void advance(Point point, unsigned steps, const uint16_t (&colors)[channels], Sink sink,
                 uint16_t grid = 0x2124, bool bridge = false) {
        constexpr int tile_w = 12, tile_h = 4;
        uint32_t dirty[height/tile_h]{};
        const Point empty{missing,missing,missing,missing};
        steps = std::min<unsigned>(width+1, std::max(1u,steps));
        // Interpolate only a short display scheduling gap with fresh telemetry.
        Point intermediate[3]{};
        bridge = bridge && steps > 1 && steps <= 4;
        if (bridge) {
            for (unsigned i=1; i<steps; ++i) {
                for (int k=0; k<channels; ++k) {
                    unsigned a=history.back()[k], b=point[k];
                    intermediate[i-1][k] = a == missing || b == missing ? missing :
                        (a*(steps-i) + b*i + steps/2)/steps;
                }
            }
        }
        auto future = [&](int pos) -> const Point & {
            if (pos == width) return point;
            if (pos + steps <= width) return history[pos+steps];
            return bridge ? intermediate[pos+steps-width-1] : empty;
        };
        if (repaint) {
            std::fill_n(dirty, height/tile_h, (1u<<((width+tile_w-1)/tile_w))-1);
        } else {
            for (int x=0; x<width; ++x) {
                const auto &a = future(x), &b = future(x+1);
                for (int k=0; k<channels; ++k) {
                    auto old = segment(history[x][k],history[x+1][k]);
                    auto next = segment(a[k],b[k]);
                    if (old == next) continue;
                    for (const auto &span : {old,next}) {
                        if (span.first == missing) continue;
                        for (int row=span.first/tile_h; row<=span.second/tile_h; ++row)
                            dirty[row] |= 1u<<(x/tile_w);
                    }
                }
            }
        }
        const size_t keep = history.size()-steps;
        std::memmove(history.data(), history.data()+steps, keep*sizeof(Point));
        std::fill(history.begin()+keep, history.end(), empty);
        if (bridge) std::copy_n(intermediate, steps-1, history.begin()+keep);
        history.back() = point;
        repaint = false;
        for (int band=0; band<height/tile_h; ++band) {
            uint32_t bits = dirty[band];
            while (bits) {
                int first = __builtin_ctz(bits), end = first;
                while (bits & (1u<<end)) { bits &= ~(1u<<end); ++end; }
                int x0 = first*tile_w, x1 = std::min(width, end*tile_w);
                int y0 = band*tile_h, stride = x1-x0;
                for (int y=0; y<tile_h; ++y)
                    std::fill_n(pixels.data()+y*stride, stride, (y+y0)%(group_height/2) ? 0 : grid);
                for (int x=x0; x<x1; ++x) {
                    for (int k=0; k<channels; ++k) {
                        auto span = segment(history[x][k],history[x+1][k]);
                        for (int y=std::max<int>(y0,span.first); y<std::min<int>(y0+tile_h,span.second+1); ++y)
                            pixels[(y-y0)*stride+x-x0] = colors[k];
                    }
                }
                sink(x0, y0, stride, tile_h, pixels.data());
            }
        }
    }
private:
    static std::pair<uint8_t,uint8_t> segment(uint8_t a, uint8_t b) {
        if (b == missing || a == missing) return {b,b};
        return {std::min(a,b),std::max(a,b)};
    }
    // Extra left neighbour preserves the slope of the first visible column.
    std::array<Point,width+1> history{};
    alignas(4) std::array<uint16_t,width*4> pixels{};
    bool repaint = true;
};
