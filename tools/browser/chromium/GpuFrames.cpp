#include "GpuFrames.h"
#include "Gpu.h"
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES3/gl3.h>
#include <GLES2/gl2ext.h>
#include <algorithm>
#include <climits>
#include <cstring>
#include <drm_fourcc.h>
#include <fcntl.h>
#include <gbm.h>
#include <sys/mman.h>
#include <unistd.h>
#include <vector>

namespace {

using Bo = std::unique_ptr<gbm_bo, decltype(&gbm_bo_destroy)>;
using Layout = gbm_import_fd_modifier_data;

// Bind only while handling this callback. Other pages use the same thread.
struct Current {
    EGLDisplay old = eglGetCurrentDisplay();
    EGLContext context = eglGetCurrentContext();
    EGLSurface draw = eglGetCurrentSurface(EGL_DRAW);
    EGLSurface read = eglGetCurrentSurface(EGL_READ);
    EGLenum api = eglQueryAPI();
    EGLDisplay display;
    bool bound;

    Current(EGLDisplay display, EGLContext target)
        : display(display)
        , bound(eglBindAPI(EGL_OPENGL_ES_API) && eglMakeCurrent(display, EGL_NO_SURFACE, EGL_NO_SURFACE, target))
    {
    }

    ~Current()
    {
        eglBindAPI(api);
        if (bound)
            eglMakeCurrent(old == EGL_NO_DISPLAY ? display : old, draw, read, context);
    }
};

GLuint program()
{
    // GL and the exported images share the same row order. Address texels
    // directly so the copy never interpolates or inverts a page.
    const char* vertex = R"(#version 300 es
void main() {
    gl_Position = vec4(gl_VertexID == 1 ? 3.0 : -1.0, gl_VertexID == 2 ? 3.0 : -1.0, 0, 1);
})";
    const char* fragment = R"(#version 300 es
precision highp float;
uniform highp sampler2D source;
uniform highp ivec2 offset;
out vec4 pixel;
void main() {
    pixel = texelFetch(source, ivec2(gl_FragCoord.xy) + offset, 0);
})";
    GLuint id = glCreateProgram();
    for (GLenum stage : { GL_VERTEX_SHADER, GL_FRAGMENT_SHADER }) {
        GLuint shader = glCreateShader(stage);
        glShaderSource(shader, 1, stage == GL_VERTEX_SHADER ? &vertex : &fragment, nullptr);
        glCompileShader(shader);
        glAttachShader(id, shader);
        glDeleteShader(shader);
    }
    glLinkProgram(id);
    GLint linked = 0;
    glGetProgramiv(id, GL_LINK_STATUS, &linked);
    if (!linked) {
        glDeleteProgram(id);
        return 0;
    }
    return id;
}

struct Device {
    int fd = -1;
    gbm_device* gbm = nullptr;
    EGLDisplay display = EGL_NO_DISPLAY;
    EGLContext context = EGL_NO_CONTEXT;
    PFNGLEGLIMAGETARGETTEXTURE2DOESPROC attach = nullptr;
    std::vector<uint64_t> renderable;
    GLint offset = -1;

    ~Device()
    {
        if (context)
            eglDestroyContext(display, context);
        if (display)
            eglTerminate(display);
        if (gbm)
            gbm_device_destroy(gbm);
        if (fd >= 0)
            close(fd);
    }

    bool start()
    {
        fd = open(Gpu::renderNode().c_str(), O_RDWR | O_CLOEXEC | O_NOFOLLOW);
        if (fd < 0 || !(gbm = gbm_create_device(fd)))
            return false;
        display = eglGetPlatformDisplay(EGL_PLATFORM_GBM_KHR, gbm, nullptr);
        if (!display || !eglInitialize(display, nullptr, nullptr) || !Gpu::matchesDisplay(display))
            return false;
        const char* extensions = eglQueryString(display, EGL_EXTENSIONS);
        if (!extensions || !std::strstr(extensions, "EGL_EXT_image_dma_buf_import_modifiers"))
            return false;
        // The compositor can read some layouts that a framebuffer cannot
        // draw into, including linear XR24 on NVIDIA.
        auto query = reinterpret_cast<PFNEGLQUERYDMABUFMODIFIERSEXTPROC>(eglGetProcAddress("eglQueryDmaBufModifiersEXT"));
        EGLuint64KHR modifiers[256];
        EGLBoolean external[256];
        EGLint count = 0;
        if (!query || !query(display, GBM_FORMAT_XRGB8888, 256, modifiers, external, &count) || count > 256)
            return false;
        for (int i = 0; i < count; ++i) {
            if (!external[i] && modifiers[i] != DRM_FORMAT_MOD_INVALID)
                renderable.push_back(modifiers[i]);
        }
        if (renderable.empty())
            return false;
        const EGLint attributes[] = { EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE };
        EGLenum api = eglQueryAPI();
        eglBindAPI(EGL_OPENGL_ES_API);
        context = eglCreateContext(display, EGL_NO_CONFIG_KHR, EGL_NO_CONTEXT, attributes);
        eglBindAPI(api);
        if (!context)
            return false;
        Current current(display, context);
        if (!current.bound)
            return false;
        const char* renderer = reinterpret_cast<const char*>(glGetString(GL_RENDERER));
        if (!renderer || !*renderer || strcasestr(renderer, "llvmpipe") || strcasestr(renderer, "softpipe") || strcasestr(renderer, "lavapipe")
            || strcasestr(renderer, "swrast") || strcasestr(renderer, "swiftshader") || strcasestr(renderer, "software"))
            return false;
        attach = reinterpret_cast<PFNGLEGLIMAGETARGETTEXTURE2DOESPROC>(eglGetProcAddress("glEGLImageTargetTexture2DOES"));
        GLuint id = program();
        if (!attach || !id)
            return false;
        glUseProgram(id);
        offset = glGetUniformLocation(id, "offset");
        glDeleteProgram(id);
        glDisable(GL_DITHER);
        glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
        return offset >= 0 && glGetError() == GL_NO_ERROR;
    }

    GLuint import(const Layout& layout) const
    {
        EGLAttrib attrs[8 + 10 * GBM_MAX_PLANES] = {
            EGL_WIDTH, layout.width, EGL_HEIGHT, layout.height, EGL_LINUX_DRM_FOURCC_EXT, layout.format
        };
        int n = 6;
        for (unsigned i = 0; i < layout.num_fds; ++i) {
            int base = i == 3 ? EGL_DMA_BUF_PLANE3_FD_EXT : EGL_DMA_BUF_PLANE0_FD_EXT + int(i) * 3;
            attrs[n++] = base;
            attrs[n++] = layout.fds[i];
            attrs[n++] = base + 1;
            attrs[n++] = layout.offsets[i];
            attrs[n++] = base + 2;
            attrs[n++] = layout.strides[i];
            if (layout.modifier != DRM_FORMAT_MOD_INVALID) {
                attrs[n++] = EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT + 2 * i;
                attrs[n++] = uint32_t(layout.modifier);
                attrs[n++] = EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT + 2 * i;
                attrs[n++] = layout.modifier >> 32;
            }
        }
        attrs[n] = EGL_NONE;
        auto image = eglCreateImage(display, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, nullptr, attrs);
        if (!image)
            return 0;
        GLuint texture = 0;
        glGenTextures(1, &texture);
        glBindTexture(GL_TEXTURE_2D, texture);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
        attach(GL_TEXTURE_2D, image);
        eglDestroyImage(display, image);
        if (glGetError() != GL_NO_ERROR) {
            glDeleteTextures(1, &texture);
            return 0;
        }
        return texture;
    }
};

Layout sourceLayout(const CefAcceleratedPaintInfo& info)
{
    Layout layout {};
    layout.width = info.extra.coded_size.width;
    layout.height = info.extra.coded_size.height;
    layout.format = info.format == CEF_COLOR_TYPE_BGRA_8888 ? GBM_FORMAT_ARGB8888 : GBM_FORMAT_ABGR8888;
    layout.num_fds = info.plane_count;
    layout.modifier = info.modifier;
    for (int i = 0; i < info.plane_count; ++i) {
        layout.fds[i] = info.planes[i].fd;
        layout.strides[i] = info.planes[i].stride;
        layout.offsets[i] = info.planes[i].offset;
    }
    return layout;
}

struct Target : GpuFrames::Frame {
    Bo bo { nullptr, gbm_bo_destroy };
    GLuint texture = 0;
    GLuint framebuffer = 0;

    void reset(bool current)
    {
        if (current) {
            glDeleteFramebuffers(1, &framebuffer);
            glDeleteTextures(1, &texture);
        }
        texture = framebuffer = 0;
        for (auto& fd : files) {
            if (fd >= 0)
                close(fd);
            fd = -1;
        }
        bo.reset();
    }

    bool create(Device& device, std::span<const uint64_t> modifiers, const CefRect& size)
    {
        bo.reset(gbm_bo_create_with_modifiers2(device.gbm, size.width, size.height, GBM_FORMAT_XRGB8888,
            modifiers.data(), modifiers.size(), GBM_BO_USE_RENDERING));
        if (!bo)
            return false;
        count = gbm_bo_get_plane_count(bo.get());
        modifier = gbm_bo_get_modifier(bo.get());
        if (count < 1 || count > 4 || std::find(modifiers.begin(), modifiers.end(), modifier) == modifiers.end())
            return false;
        Layout layout {};
        layout.width = size.width;
        layout.height = size.height;
        layout.format = GBM_FORMAT_XRGB8888;
        layout.num_fds = count;
        layout.modifier = modifier;
        for (int i = 0; i < count; ++i) {
            files[i] = gbm_bo_get_fd_for_plane(bo.get(), i);
            strides[i] = gbm_bo_get_stride_for_plane(bo.get(), i);
            offsets[i] = gbm_bo_get_offset(bo.get(), i);
            if (files[i] < 0 || !strides[i] || strides[i] > INT_MAX || offsets[i] > INT_MAX)
                return false;
            layout.fds[i] = files[i];
            layout.strides[i] = strides[i];
            layout.offsets[i] = offsets[i];
        }
        texture = device.import(layout);
        if (!texture)
            return false;
        glGenFramebuffers(1, &framebuffer);
        glBindFramebuffer(GL_FRAMEBUFFER, framebuffer);
        glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, texture, 0);
        return glCheckFramebufferStatus(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE && glGetError() == GL_NO_ERROR;
    }
};

class Frames final : public GpuFrames {
public:
    Frames(std::shared_ptr<Device> device, std::vector<uint64_t> modifiers)
        : device_(std::move(device))
        , modifiers_(std::move(modifiers))
    {
    }

    ~Frames() override { discard(); }

    void discard() override
    {
        Current current(device_->display, device_->context);
        for (auto& target : targets_)
            target.reset(current.bound);
        if (current.bound)
            glDeleteTextures(1, &popup_);
        popup_ = 0;
        changed_ = true;
    }

    void popupChanged() override { changed_ = true; }

    const Frame* draw(size_t slot, const CefAcceleratedPaintInfo& info, const CefRect& bounds,
        const CefRect& dirty, const CefRect& popup, const unsigned char* popupPixels) override
    {
        Current current(device_->display, device_->context);
        if (!current.bound)
            return nullptr;
        auto& target = targets_[slot];
        if (!target.framebuffer && !target.create(*device_, modifiers_, bounds))
            return nullptr;
        GLuint source = device_->import(sourceLayout(info));
        if (!source)
            return nullptr;
        glBindFramebuffer(GL_FRAMEBUFFER, target.framebuffer);
        glViewport(0, 0, bounds.width, bounds.height);
        glEnable(GL_SCISSOR_TEST);
        glScissor(dirty.x, dirty.y, dirty.width, dirty.height);
        glUniform2i(device_->offset, info.extra.content_rect.x, info.extra.content_rect.y);
        glDrawArrays(GL_TRIANGLES, 0, 3);
        if (!popup.IsEmpty()) {
            if (!popup_)
                glGenTextures(1, &popup_);
            glBindTexture(GL_TEXTURE_2D, popup_);
            if (changed_) {
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
                // CEF popup pixels arrive in BGRA order.
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_SWIZZLE_R, GL_BLUE);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_SWIZZLE_B, GL_RED);
                glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, popup.width, popup.height, 0, GL_RGBA, GL_UNSIGNED_BYTE, popupPixels);
                changed_ = false;
            }
            glViewport(popup.x, popup.y, popup.width, popup.height);
            glUniform2i(device_->offset, -popup.x, -popup.y);
            glEnable(GL_BLEND);
            glDrawArrays(GL_TRIANGLES, 0, 3);
            glDisable(GL_BLEND);
        } else if (popup_) {
            glDeleteTextures(1, &popup_);
            popup_ = 0;
            changed_ = true;
        }
        // CEF reuses the source as soon as OnAcceleratedPaint returns.
        // Finish reading it and writing Stage's image before either handoff.
        glFinish();
        glDeleteTextures(1, &source);
        return glGetError() == GL_NO_ERROR ? &target : nullptr;
    }

    // A popup and the page paint separately. Retain only the clipped popup
    // across callbacks, then composite it on the GPU with the next page.
    bool readPopup(const CefAcceleratedPaintInfo& info, const CefRect& source, unsigned char* dst, int dstWidth) override
    {
        auto layout = sourceLayout(info);
        Current current(device_->display, device_->context);
        auto texture = current.bound ? device_->import(layout) : 0;
        if (texture) {
            GLuint framebuffer = 0;
            glGenFramebuffers(1, &framebuffer);
            glBindFramebuffer(GL_FRAMEBUFFER, framebuffer);
            glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, texture, 0);
            bool complete = glCheckFramebufferStatus(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE;
            if (complete) {
                glPixelStorei(GL_PACK_ROW_LENGTH, dstWidth);
                glReadPixels(source.x, source.y, source.width, source.height, GL_RGBA, GL_UNSIGNED_BYTE, dst);
                glPixelStorei(GL_PACK_ROW_LENGTH, 0);
            }
            glDeleteFramebuffers(1, &framebuffer);
            glDeleteTextures(1, &texture);
            if (glGetError() == GL_NO_ERROR && complete) {
                toBgra(dst, source, dstWidth);
                return true;
            }
        }

        // A layout that EGL cannot import may still support a GBM read map.
        Bo bo(gbm_bo_import(device_->gbm, GBM_BO_IMPORT_FD_MODIFIER, &layout, 0), gbm_bo_destroy);
        if (!bo)
            return false;
        uint32_t stride = 0;
        void* map = nullptr;
        auto* src = static_cast<unsigned char*>(gbm_bo_map(bo.get(), source.x, source.y, source.width, source.height,
            GBM_BO_TRANSFER_READ, &stride, &map));
        if (!src || src == MAP_FAILED)
            return false;
        if (stride >= uint32_t(source.width * 4)) {
            for (int y = 0; y < source.height; ++y)
                std::memcpy(dst + y * dstWidth * 4, src + size_t(y) * stride, source.width * 4);
        }
        gbm_bo_unmap(bo.get(), map);
        if (stride < uint32_t(source.width * 4))
            return false;
        if (info.format == CEF_COLOR_TYPE_RGBA_8888)
            toBgra(dst, source, dstWidth);
        return true;
    }

private:
    static void toBgra(unsigned char* dst, const CefRect& source, int width)
    {
        for (int y = 0; y < source.height; ++y) {
            auto* pixel = dst + y * width * 4;
            for (int x = 0; x < source.width; ++x, pixel += 4)
                std::swap(pixel[0], pixel[2]);
        }
    }

    std::shared_ptr<Device> device_;
    std::vector<uint64_t> modifiers_;
    std::array<Target, 2> targets_;
    GLuint popup_ = 0;
    bool changed_ = true;
};

}

std::unique_ptr<GpuFrames> GpuFrames::create(std::span<const uint64_t> modifiers)
{
    if (modifiers.empty() || !Gpu::enabled())
        return {};
    static std::weak_ptr<Device> shared;
    auto device = shared.lock();
    if (!device) {
        device = std::make_shared<Device>();
        if (!device->start())
            return {};
    }
    std::vector<uint64_t> allowed;
    for (auto modifier : modifiers) {
        if (std::find(device->renderable.begin(), device->renderable.end(), modifier) != device->renderable.end())
            allowed.push_back(modifier);
    }
    if (allowed.empty())
        return {};
    if (shared.expired()) {
        // Test the full export and import path before choosing a capture mode.
        Current current(device->display, device->context);
        Target probe;
        bool usable = current.bound && probe.create(*device, allowed, { 0, 0, 64, 64 });
        probe.reset(current.bound);
        if (!usable)
            return {};
        shared = device;
    }
    return std::make_unique<Frames>(std::move(device), std::move(allowed));
}
