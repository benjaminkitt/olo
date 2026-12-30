#include "Browser.h"
#include "Gpu.h"
#include <algorithm>
#include <climits>
#include <cmath>
#include <cstring>
#include <fcntl.h>
#include <gbm.h>
#include <sys/mman.h>
#include <unistd.h>

namespace {

// All pages share CEF's UI thread. A release carries only its lease number.
uint64_t sequence = 0;
constexpr int maxDimension = 16384;

CefRect intersect(const CefRect& a, const CefRect& b)
{
    int x = std::max(a.x, b.x);
    int y = std::max(a.y, b.y);
    int64_t right = std::min(int64_t(a.x) + a.width, int64_t(b.x) + b.width);
    int64_t bottom = std::min(int64_t(a.y) + a.height, int64_t(b.y) + b.height);
    if (x >= right || y >= bottom)
        return {};
    return { x, y, int(right - x), int(bottom - y) };
}

void copyRect(unsigned char* dst, int dstWidth, const unsigned char* src, int srcWidth, int width, int height)
{
    if (width == srcWidth && width == dstWidth) {
        std::memcpy(dst, src, size_t(width) * height * 4);
        return;
    }
    for (int row = 0; row < height; ++row)
        std::memcpy(dst + row * dstWidth * 4, src + row * srcWidth * 4, width * 4);
}

}

void Render::Buffer::reset()
{
    // Stage owns a duplicate until it releases this lease, even on resize.
    if (pixels)
        munmap(pixels, length);
    if (fd >= 0)
        close(fd);
    pixels = nullptr;
    fd = -1;
}

bool Render::Buffer::allocate(size_t bytes)
{
    fd = memfd_create("olo-chromium", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd >= 0 && ftruncate(fd, bytes) == 0
        && fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL) == 0) {
        auto* mapping = mmap(nullptr, bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (mapping != MAP_FAILED) {
            pixels = static_cast<unsigned char*>(mapping);
            length = bytes;
            return true;
        }
    }
    reset();
    return false;
}

bool Render::enableGpu()
{
    auto* page = static_cast<Page*>(this);
    // A window's capture type is fixed at creation. Once an unreadable
    // texture forces a reload, request CEF's bitmap callback for new views.
    if (!Gpu::enabled() || page->owner.textureFailed)
        return false;
    const auto& options = page->owner.options;
    gpu_ = GpuFrames::create({ options.modifiers, options.modifier_count });
    accelerated_ = bool(gpu_);
    if (!accelerated_)
        page->send("fallback");
    return accelerated_;
}

void Render::useBitmap()
{
    if (!accelerated_)
        return;
    accelerated_ = false;
    // A compositor rejection can arrive while the other image is in use.
    // Retire both IDs and repopulate the next free slot in its entirety.
    discardBuffers(true);
    static_cast<Page*>(this)->send("fallback");
}

void Render::fallback()
{
    if (!accelerated_)
        return;
    useBitmap();
    auto* page = static_cast<Page*>(this);
    if (page->browser && page->visible)
        page->browser->GetHost()->Invalidate(PET_VIEW);
}

void Render::discardBuffers(bool keepPopup)
{
    // Stage caches a wl_buffer by (installation, bitmap). A new mapping
    // needs a fresh key even when the tab returns at its previous size.
    installation_ = ++sequence;
    for (auto& buffer : buffers_) {
        buffer.reset();
        buffer.dirty = bounds_;
    }
    if (gpu_)
        gpu_->discard();
    if (!keepPopup) {
        popupBounds_ = {};
        popupClip_ = {};
        std::vector<unsigned char>().swap(popupPixels_);
    }
    capture_ = 0;
    deferred_ = false;
}

void Render::resize(const Json& command)
{
    auto width = command.at("width").get<int64_t>();
    auto height = command.at("height").get<int64_t>();
    auto ratio = command.at("scale").get<double>();
    auto* page = static_cast<Page*>(this);
    if (width < 1 || height < 1 || width > maxDimension || height > maxDimension || !(ratio >= 0.25 && ratio <= 8)) {
        page->send("error", { { "message", "Invalid Chromium page size" } });
        return;
    }
    if (installation_ && width == pixelWidth() && height == pixelHeight() && ratio == scale_)
        return;
    bounds_ = CefRect(0, 0, int(width), int(height));
    scale_ = ratio;
    // Stage rounds both edges. CEF rounds the scaled size up. Use the
    // nearest whole point that covers the requested pixels and crop any
    // excess at the right or bottom edge.
    auto points = [ratio](int64_t pixels) {
        int n = std::lround(pixels / ratio);
        return std::ceil(n * float(ratio)) < pixels ? n + 1 : n;
    };
    view_ = CefRect(0, 0, points(width), points(height));
    discardBuffers();
    if (page->browser) {
        auto host = page->browser->GetHost();
        host->NotifyScreenInfoChanged();
        host->WasResized();
        if (page->visible)
            host->Invalidate(PET_VIEW);
    }
}

void Render::setVisible(bool visible)
{
    auto* page = static_cast<Page*>(this);
    page->visible = visible;
    if (!visible) {
        page->cancelThemePaint();
        discardBuffers();
    }
    if (page->browser) {
        auto host = page->browser->GetHost();
        host->WasHidden(!visible);
        // Browser also asks for a static page again after dismissing a panel.
        if (visible)
            host->Invalidate(PET_VIEW);
    }
}

bool Render::releaseFrame(uint64_t lease)
{
    for (auto& buffer : buffers_) {
        if (!lease || lease != buffer.lease)
            continue;
        buffer.lease = 0;
        auto* page = static_cast<Page*>(this);
        if (deferred_ && !page->closing && page->browser) {
            deferred_ = false;
            page->browser->GetHost()->Invalidate(PET_VIEW);
        }
        return true;
    }
    return false;
}

void Render::GetViewRect(CefRefPtr<CefBrowser>, CefRect& rect)
{
    rect = view_;
}

bool Render::GetScreenInfo(CefRefPtr<CefBrowser>, CefScreenInfo& info)
{
    info.device_scale_factor = float(scale_);
    info.depth = 24;
    info.depth_per_component = 8;
    info.rect = info.available_rect = view_;
    return true;
}

bool Render::GetScreenPoint(CefRefPtr<CefBrowser>, int x, int y, int& screenX, int& screenY)
{
    screenX = std::lround(x * scale_);
    screenY = std::lround(y * scale_);
    return true;
}

void Render::OnScrollOffsetChanged(CefRefPtr<CefBrowser>, double x, double y)
{
    static_cast<Page*>(this)->scrolled(x, y);
}

void Render::damage(const CefRect& rect)
{
    auto area = intersect(bounds_, rect);
    if (area.IsEmpty())
        return;
    // Each bitmap may have missed different paints while Stage held it.
    for (auto& buffer : buffers_) {
        auto& dirty = buffer.dirty;
        if (dirty.IsEmpty()) {
            dirty = area;
            continue;
        }
        int x = std::min(dirty.x, area.x);
        int y = std::min(dirty.y, area.y);
        dirty.Set(x, y, std::max(dirty.x + dirty.width, area.x + area.width) - x,
            std::max(dirty.y + dirty.height, area.y + area.height) - y);
    }
}

void Render::OnPopupShow(CefRefPtr<CefBrowser> browser, bool show)
{
    if (!show)
        OnPopupSize(browser, {});
}

void Render::OnPopupSize(CefRefPtr<CefBrowser> browser, const CefRect& rect)
{
    if (popupBounds_ == rect)
        return;
    popupBounds_ = rect;
    if (!popupClip_.IsEmpty()) {
        damage(popupClip_);
        popupClip_ = {};
        std::vector<unsigned char>().swap(popupPixels_);
        browser->GetHost()->Invalidate(PET_VIEW);
    }
}

void Render::blendPopup(Buffer& buffer)
{
    auto area = intersect(buffer.dirty, popupClip_);
    for (int y = area.y; y < area.y + area.height; ++y) {
        auto* src = popupPixels_.data() + ((y - popupClip_.y) * popupClip_.width + area.x - popupClip_.x) * 4;
        auto* dst = buffer.pixels + (y * pixelWidth() + area.x) * 4;
        for (int x = 0; x < area.width; ++x, src += 4, dst += 4) {
            // Chromium supplies premultiplied BGRA, including menu shadows.
            for (int i = 0; i < 3; ++i)
                dst[i] = src[i] + (dst[i] * (255 - src[3]) + 127) / 255;
        }
    }
}

void Render::OnPaint(CefRefPtr<CefBrowser> browser, PaintElementType type, const RectList& dirtyRects,
    const void* data, int width, int height)
{
    if (data)
        paint(browser, type, dirtyRects, static_cast<const unsigned char*>(data), width, height, nullptr);
}

void Render::OnAcceleratedPaint(CefRefPtr<CefBrowser> browser, PaintElementType type, const RectList& dirtyRects,
    const CefAcceleratedPaintInfo& info)
{
    auto* page = static_cast<Page*>(this);
    auto& extra = info.extra;
    CefRect coded(0, 0, extra.coded_size.width, extra.coded_size.height);
    CefRect visible(extra.visible_rect);
    CefRect content(extra.content_rect);
    if (page->closing || !page->visible || content.IsEmpty())
        return;
    bool valid = gpu_ && info.plane_count >= 1 && info.plane_count <= 4
        && (info.format == CEF_COLOR_TYPE_BGRA_8888 || info.format == CEF_COLOR_TYPE_RGBA_8888)
        && intersect(coded, visible) == visible && intersect(visible, content) == content;
    for (int i = 0; valid && i < info.plane_count; ++i) {
        const auto& plane = info.planes[i];
        valid = plane.fd >= 0 && plane.offset <= INT_MAX && plane.stride > 0 && plane.stride <= INT_MAX;
    }
    if (!valid) {
        page->owner.textureFailed = true;
        useBitmap();
        page->send("error", { { "message", "Chromium returned an invalid page texture" } });
        return;
    }
    // Video capture can pad the allocation and letterbox an old frame
    // during resize. Only the content rectangle holds page pixels.
    paint(browser, type, dirtyRects, nullptr, content.width, content.height, &info);
}

void Render::paint(CefRefPtr<CefBrowser> browser, PaintElementType type, const RectList& dirtyRects,
    const unsigned char* src, int width, int height, const CefAcceleratedPaintInfo* info)
{
    auto* page = static_cast<Page*>(this);
    if (page->closing || !page->visible || width < 1 || height < 1)
        return;
    auto copy = [&](unsigned char* dst, int dstWidth, CefRect area) {
        if (info) {
            area.x += info->extra.content_rect.x;
            area.y += info->extra.content_rect.y;
            if (gpu_->read(*info, area, dst, dstWidth))
                return true;
            page->owner.textureFailed = true;
            useBitmap();
            page->send("error", { { "message", "Chromium could not read the page texture" } });
            return false;
        }
        copyRect(dst, dstWidth, src + (area.y * width + area.x) * 4, width, area.width, area.height);
        return true;
    };
    if (type == PET_POPUP) {
        if (popupBounds_.IsEmpty() || width > maxDimension || height > maxDimension)
            return;
        int x = std::lround(popupBounds_.x * scale_);
        int y = std::lround(popupBounds_.y * scale_);
        damage(popupClip_);
        popupClip_ = intersect(bounds_, { x, y, width, height });
        auto& clip = popupClip_;
        popupPixels_.resize(size_t(clip.width) * clip.height * 4);
        if (!clip.IsEmpty()) {
            if (!copy(popupPixels_.data(), clip.width, { clip.x - x, clip.y - y, clip.width, clip.height })) {
                popupClip_ = {};
                return;
            }
            damage(clip);
            if (gpu_)
                gpu_->popupChanged();
        }
        browser->GetHost()->Invalidate(PET_VIEW);
        return;
    }
    // A paint for the old viewport can arrive after a resize.
    if (width < pixelWidth() || height < pixelHeight()
        || width != std::ceil(view_.width * float(scale_)) || height != std::ceil(view_.height * float(scale_)))
        return;
    // Ink and paper change in separate renderer commands. Keep the last
    // complete frame on screen until both have painted. The next paint
    // refreshes both slots as each lease returns to Browser.
    if (page->holdThemePaint()) {
        damage(bounds_);
        return;
    }
    // A software popup or stale paint says nothing about the current page.
    if (!info)
        useBitmap();
    if (info && info->extra.has_capture_counter) {
        if (info->extra.capture_counter != capture_ + 1)
            damage(bounds_);
        capture_ = info->extra.capture_counter;
    }
    if (dirtyRects.empty())
        damage(bounds_);
    for (auto rect : dirtyRects) {
        if (info) {
            rect = intersect(rect, info->extra.content_rect);
            if (rect.IsEmpty())
                continue;
            rect.x -= info->extra.content_rect.x;
            rect.y -= info->extra.content_rect.y;
        }
        damage(rect);
    }
    auto it = std::find_if(buffers_.begin(), buffers_.end(), [](const Buffer& b) { return !b.lease; });
    if (it == buffers_.end()) {
        // CEF lends us the source only for this call. Ask for its latest
        // pixels once Stage returns either buffer.
        deferred_ = true;
        return;
    }
    deferred_ = false;
    auto& buffer = *it;
    if (buffer.dirty.IsEmpty())
        return;
    size_t slot = it - buffers_.begin();
    const GpuFrames::Frame* frame = nullptr;
    if (accelerated_) {
        frame = gpu_->draw(slot, *info, bounds_, buffer.dirty, popupClip_, popupPixels_.data());
        if (!frame)
            useBitmap();
    }
    auto rect = buffer.dirty;
    if (!frame) {
        if (!buffer.pixels && !buffer.allocate(size_t(pixelWidth()) * pixelHeight() * 4)) {
            page->send("error", { { "message", "Chromium could not allocate a page bitmap" } });
            return;
        }
        if (!copy(buffer.pixels + (rect.y * pixelWidth() + rect.x) * 4, pixelWidth(), rect))
            return;
        blendPopup(buffer);
    }
    buffer.dirty = {};
    buffer.lease = ++sequence;
    Json event {
        { "page", browser->GetIdentifier() }, { "installation", installation_ }, { "bitmap", slot },
        { "width", pixelWidth() }, { "height", pixelHeight() }, { "scale", scale_ },
        { "storage_width", pixelWidth() }, { "storage_height", pixelHeight() },
        { "damage", { rect.x, rect.y, rect.width, rect.height } }, { "lease", buffer.lease },
    };
    if (frame) {
        event["fourcc"] = GBM_FORMAT_XRGB8888;
        event["modifier"] = frame->modifier;
        for (int i = 0; i < frame->count; ++i)
            event["planes"].push_back({ { "offset", frame->offsets[i] }, { "stride", frame->strides[i] } });
        page->send("frame", std::move(event), std::span<const int>(frame->files.data(), frame->count));
    } else {
        event["bgra"] = true;
        event["planes"] = Json::array({ { { "offset", 0 }, { "stride", pixelWidth() * 4 } } });
        page->send("frame", std::move(event), buffer.fd);
    }
}
