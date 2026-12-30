#pragma once

#include "GpuFrames.h"
#include <array>
#include <cstdint>
#include <nlohmann/json.hpp>
#include <vector>

using Json = nlohmann::json;

class Render : public CefRenderHandler {
public:
    bool enableGpu();
    void fallback();
    void resize(const Json& command);
    void setVisible(bool visible);
    bool releaseFrame(uint64_t lease);
    double scale() const { return scale_; }
    int pixelWidth() const { return bounds_.width; }
    int pixelHeight() const { return bounds_.height; }

    void GetViewRect(CefRefPtr<CefBrowser>, CefRect&) override;
    bool GetScreenInfo(CefRefPtr<CefBrowser>, CefScreenInfo&) override;
    bool GetScreenPoint(CefRefPtr<CefBrowser>, int x, int y, int& screenX, int& screenY) override;
    void OnPopupShow(CefRefPtr<CefBrowser>, bool show) override;
    void OnPopupSize(CefRefPtr<CefBrowser>, const CefRect&) override;
    void OnPaint(CefRefPtr<CefBrowser>, PaintElementType, const RectList&, const void*, int width, int height) override;
    void OnAcceleratedPaint(CefRefPtr<CefBrowser>, PaintElementType, const RectList&, const CefAcceleratedPaintInfo&) override;
    void OnScrollOffsetChanged(CefRefPtr<CefBrowser>, double x, double y) override;

private:
    struct Buffer {
        Buffer() = default;
        Buffer(const Buffer&) = delete;
        Buffer& operator=(const Buffer&) = delete;
        ~Buffer() { reset(); }
        void reset();
        bool allocate(size_t bytes);

        int fd = -1;
        size_t length = 0;
        unsigned char* pixels = nullptr;
        uint64_t lease = 0;
        CefRect dirty;
    };

    void paint(CefRefPtr<CefBrowser>, PaintElementType, const RectList&, const unsigned char*, int width, int height,
        const CefAcceleratedPaintInfo*);
    void useBitmap();
    void discardBuffers(bool keepPopup = false);
    void damage(const CefRect&);
    void blendPopup(Buffer&);

    double scale_ = 1;
    CefRect bounds_ { 0, 0, 1, 1 };
    CefRect view_ { 0, 0, 1, 1 };
    std::unique_ptr<GpuFrames> gpu_;
    bool accelerated_ = false;
    uint64_t capture_ = 0;
    bool deferred_ = false;
    std::array<Buffer, 2> buffers_;
    uint64_t installation_ = 0;
    CefRect popupBounds_;
    CefRect popupClip_;
    std::vector<unsigned char> popupPixels_;
};
