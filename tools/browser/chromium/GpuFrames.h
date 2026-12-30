#pragma once

#include "include/cef_render_handler.h"
#include <array>
#include <memory>
#include <span>

class GpuFrames {
public:
    struct Frame {
        int count = 0;
        uint64_t modifier = 0;
        std::array<int, 4> files { -1, -1, -1, -1 };
        std::array<uint32_t, 4> offsets {};
        std::array<uint32_t, 4> strides {};
    };

    static std::unique_ptr<GpuFrames> create(std::span<const uint64_t> modifiers);
    virtual ~GpuFrames() = default;
    virtual void discard() = 0;
    virtual void popupChanged() = 0;

    // The caller has obtained a free slot from Stage. The returned files
    // belong to that slot. The CEF source belongs to this callback alone.
    virtual const Frame* draw(size_t slot, const CefAcceleratedPaintInfo&, const CefRect& bounds,
        const CefRect& dirty, const CefRect& popup, const unsigned char* popupPixels) = 0;
    virtual bool readPopup(const CefAcceleratedPaintInfo&, const CefRect& source, unsigned char* dst, int dstWidth) = 0;
};
