// A real dma-buf stands in for CEF's borrowed page texture. Import each
// result independently, as Stage does, after the producer reuses its image.
#include "chromium/Gpu.h"
#include "chromium/GpuFrames.h"
#include <EGL/eglext.h>
#include <GLES3/gl3.h>
#include <GLES2/gl2ext.h>
#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <drm_fourcc.h>
#include <fcntl.h>
#include <gbm.h>
#include <sys/stat.h>
#include <unistd.h>
#include <vector>
#include <xf86drm.h>

namespace {

uint64_t modifier;
const CefRect bounds(0, 0, 65, 37);
const CefRect popup(3, 5, 1, 1);
const unsigned char menu[] = { 39, 104, 219, 255 };
using Bo = std::unique_ptr<gbm_bo, decltype(&gbm_bo_destroy)>;

void check(bool ok, const char* message)
{
    if (!ok) {
        std::fprintf(stderr, "chromium-gpu-check: %s\n", message);
        std::exit(1);
    }
}

dev_t number(const char* path)
{
    struct stat st {};
    check(stat(path, &st) == 0 && S_ISCHR(st.st_mode), "Cannot identify the device");
    return st.st_rdev;
}

void checkModes(dev_t node)
{
    OloLaunch launch {};
    auto line = CefCommandLine::CreateCommandLine();
    check(Gpu::select(launch), "An explicit software launch was refused");
    Gpu::configure(line);
    check(!Gpu::enabled() && line->HasSwitch("disable-gpu") && line->GetSwitchValue("ozone-platform") == "headless",
        "Only a software launch should disable Chromium acceleration");

    launch.gpu_device = node;
    check(!Gpu::select(launch), "A device with no offered layout requested software");
    uint64_t invalid = DRM_FORMAT_MOD_INVALID;
    launch.modifier_count = 1;
    launch.modifiers = &invalid;
    check(!Gpu::select(launch), "A hardware launch with no usable layout was accepted");
    launch.modifiers = &modifier;
    launch.gpu_device = 0;
    check(!Gpu::select(launch), "A layout without a device was accepted");
}

void selectNode(dev_t offered, dev_t expected)
{
    auto line = CefCommandLine::CreateCommandLine();
    OloLaunch launch {};
    launch.gpu_device = offered;
    launch.modifiers = &modifier;
    launch.modifier_count = 1;
    if (!expected) {
        check(!Gpu::select(launch) && !Gpu::enabled() && !GpuFrames::create({ &modifier, 1 }),
            "An unrelated device allowed GPU rendering");
        return;
    }
    check(Gpu::select(launch), "The offered GPU was refused");
    Gpu::configure(line);
    check(!line->HasSwitch("disable-gpu") && line->HasSwitch("disable-software-rasterizer")
        && line->HasSwitch("enable-gpu-rasterization"), "A hardware launch permitted software rasterization");
    check(number(line->GetSwitchValue("render-node-override").ToString().c_str()) == expected
        && number(Gpu::renderNode().c_str()) == expected, "Chromium and its frame copies must use the compositor's GPU");
}

// NVIDIA advertises linear images only for external sampling. Use a format
// the local EGL driver can actually render and import on both sides.
std::vector<uint64_t> layouts(gbm_device* device, unsigned format)
{
    auto query = reinterpret_cast<PFNEGLQUERYDMABUFMODIFIERSEXTPROC>(eglGetProcAddress("eglQueryDmaBufModifiersEXT"));
    EGLuint64KHR modifiers[256];
    EGLBoolean external[256];
    EGLint count = 0;
    check(query && query(eglGetCurrentDisplay(), format, 256, modifiers, external, &count) && count <= 256, "Cannot query DRM layouts");
    std::vector<uint64_t> result;
    for (int i = 0; i < count; ++i) {
        if (!external[i] && modifiers[i] != DRM_FORMAT_MOD_INVALID
            && gbm_device_get_format_modifier_plane_count(device, format, modifiers[i]) == 1)
            result.push_back(modifiers[i]);
    }
    return result;
}

struct Texture {
    GLuint texture;
    GLuint framebuffer;

    Texture(unsigned format, int fd, int width, int height, uint32_t stride, uint32_t offset)
    {
        auto attach = reinterpret_cast<PFNGLEGLIMAGETARGETTEXTURE2DOESPROC>(eglGetProcAddress("glEGLImageTargetTexture2DOES"));
        EGLAttrib attrs[] = {
            EGL_WIDTH, width, EGL_HEIGHT, height, EGL_LINUX_DRM_FOURCC_EXT, format,
            EGL_DMA_BUF_PLANE0_FD_EXT, fd, EGL_DMA_BUF_PLANE0_PITCH_EXT, stride, EGL_DMA_BUF_PLANE0_OFFSET_EXT, offset,
            EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, uint32_t(modifier), EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, uint32_t(modifier >> 32), EGL_NONE
        };
        auto display = eglGetCurrentDisplay();
        auto image = eglCreateImage(display, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, nullptr, attrs);
        check(attach && image, "Cannot import the texture in the independent EGL context");
        glGenTextures(1, &texture);
        glBindTexture(GL_TEXTURE_2D, texture);
        attach(GL_TEXTURE_2D, image);
        eglDestroyImage(display, image);
        glGenFramebuffers(1, &framebuffer);
        glBindFramebuffer(GL_FRAMEBUFFER, framebuffer);
        glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, texture, 0);
        check(glCheckFramebufferStatus(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE, "Cannot use the imported framebuffer");
    }

    ~Texture()
    {
        glDeleteFramebuffers(1, &framebuffer);
        glDeleteTextures(1, &texture);
    }
};

void fill(const Texture& texture, unsigned char blue)
{
    unsigned char bytes[80 * 48 * 4];
    for (int y = 0; y < 48; ++y) {
        for (int x = 0; x < 80; ++x) {
            auto* pixel = bytes + (y * 80 + x) * 4;
            pixel[0] = x;
            pixel[1] = y;
            pixel[2] = blue;
            pixel[3] = 255;
        }
    }
    glBindTexture(GL_TEXTURE_2D, texture.texture);
    glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, 80, 48, GL_RGBA, GL_UNSIGNED_BYTE, bytes);
    glFinish();
    check(glGetError() == GL_NO_ERROR, "Cannot write the source image");
}

void verify(const GpuFrames::Frame* frame, int blue, bool hasMenu)
{
    check(frame && frame->modifier == modifier && frame->count == 1, "Expected an XR24 frame in the offered layout");
    Texture copy(GBM_FORMAT_XRGB8888, frame->files[0], bounds.width, bounds.height, frame->strides[0], frame->offsets[0]);
    std::vector<unsigned char> pixels(bounds.width * bounds.height * 4);
    glReadPixels(0, 0, bounds.width, bounds.height, GL_RGBA, GL_UNSIGNED_BYTE, pixels.data());
    check(glGetError() == GL_NO_ERROR, "Stage could not read the copy");
    for (int y = 0; y < bounds.height; ++y) {
        for (int x = 0; x < bounds.width; ++x) {
            auto* p = pixels.data() + (y * bounds.width + x) * 4;
            if (hasMenu && popup.Contains(x, y))
                check(p[0] == menu[2] && p[1] == menu[1] && p[2] == menu[0], "The menu did not cover the page");
            else
                check(p[2] == blue && p[1] == y + 7 && p[0] == x + 5, "Page pixels changed, moved or have the wrong color");
        }
    }
}

void exercise(gbm_device* device)
{
    const uint64_t offered[] = { DRM_FORMAT_MOD_INVALID, modifier };
    auto frames = GpuFrames::create(offered);
    check(bool(frames), "Could not share a renderable buffer on this GPU");
    check(!GpuFrames::create({ offered, 1 }), "An unsupported layout enabled shared capture");
    Bo bo(gbm_bo_create_with_modifiers2(device, 80, 48, GBM_FORMAT_ARGB8888, &modifier, 1, GBM_BO_USE_RENDERING), gbm_bo_destroy);
    check(bo && gbm_bo_get_modifier(bo.get()) == modifier, "Could not allocate the CEF image");
    CefAcceleratedPaintInfo info;
    info.plane_count = 1;
    info.modifier = modifier;
    info.format = CEF_COLOR_TYPE_BGRA_8888;
    info.extra.coded_size = { 80, 48 };
    info.extra.visible_rect = { 0, 0, 80, 48 };
    info.extra.content_rect = { 5, 7, bounds.width, bounds.height };
    info.planes[0].stride = gbm_bo_get_stride(bo.get());
    info.planes[0].fd = gbm_bo_get_fd(bo.get());
    check(info.planes[0].fd >= 0, "The source allocation cannot be exported");

    Texture texture(GBM_FORMAT_ARGB8888, info.planes[0].fd, 80, 48, info.planes[0].stride, 0);
    fill(texture, 90);
    auto* first = frames->draw(0, info, bounds, bounds, popup, menu);
    fill(texture, 175);
    auto* second = frames->draw(1, info, bounds, bounds, {}, nullptr);
    fill(texture, 221);
    check(first && first->count == 1, "Missing first frame");
    auto held = *first;
    held.files[0] = fcntl(first->files[0], F_DUPFD_CLOEXEC, 0);
    check(held.files[0] >= 0, "Cannot hold the first frame for Stage");
    verify(second, 175, false);

    // Reject the second frame while Stage still holds the first. Stage
    // must be able to finish drawing it after the worker drops both slots.
    frames->discard();
    verify(&held, 90, true);
    close(held.files[0]);
    // A clipped popup must contain the latest source. Leave a row gap to test pitch.
    unsigned char bitmap[24] {};
    check(frames->readPopup(info, { 5, 7, 2, 2 }, bitmap, 3), "The popup transfer could not read the source");
    check(bitmap[0] == 221 && bitmap[8] == 0 && bitmap[12] == 221 && bitmap[13] == 8 && bitmap[14] == 5,
        "The popup transfer lost the current frame or ignored its stride");
    close(info.planes[0].fd);
}

}

int main(int argc, char** argv)
{
    check(argc == 2, "Expected a render node");
    auto node = number(argv[1]);
    int fd = open(argv[1], O_RDWR | O_CLOEXEC);
    check(fd >= 0 && drmGetNodeTypeFromFd(fd) == DRM_NODE_RENDER, "Cannot open the render node");
    auto* gbm = gbm_create_device(fd);
    check(gbm, "GBM refused the render node");
    auto display = eglGetPlatformDisplay(EGL_PLATFORM_GBM_KHR, gbm, nullptr);
    check(display && eglInitialize(display, nullptr, nullptr), "Cannot initialize the independent display");
    EGLint attributes[] = { EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE };
    auto context = eglCreateContext(display, EGL_NO_CONFIG_KHR, EGL_NO_CONTEXT, attributes);
    check(context && eglMakeCurrent(display, EGL_NO_SURFACE, EGL_NO_SURFACE, context), "Cannot initialize the independent context");
    auto input = layouts(gbm, GBM_FORMAT_ARGB8888);
    auto output = layouts(gbm, GBM_FORMAT_XRGB8888);
    auto selected = std::find_if(output.begin(), output.end(), [&](uint64_t m) {
        return std::find(input.begin(), input.end(), m) != input.end();
    });
    check(selected != output.end(), "The GPU needs a renderable layout for both AR24 and XR24");
    modifier = *selected;
    auto renderer = reinterpret_cast<const char*>(glGetString(GL_RENDERER));
    std::printf("Checking %s on %s with modifier %#llx.\n", argv[1], renderer, static_cast<unsigned long long>(modifier));
    checkModes(node);
    selectNode(number("/dev/null"), 0);
    drmDevicePtr device = nullptr;
    check(drmGetDevice2(fd, 0, &device) == 0, "Cannot identify the DRM card");
    if (device->available_nodes & (1 << DRM_NODE_PRIMARY))
        selectNode(number(device->nodes[DRM_NODE_PRIMARY]), node);
    drmFreeDevice(&device);
    selectNode(node, node);
    exercise(gbm);
    eglMakeCurrent(display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    eglDestroyContext(display, context);
    eglTerminate(display);
    gbm_device_destroy(gbm);
    close(fd);
    std::printf("%s passed GPU selection, independent frame copies and popup transfers.\n", argv[1]);
}
