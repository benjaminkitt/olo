#include "Gpu.h"
#include <EGL/eglext.h>
#include <algorithm>
#include <cstdlib>
#include <drm_fourcc.h>
#include <fcntl.h>
#include <memory>
#include <string_view>
#include <sys/stat.h>
#include <unistd.h>
#include <xf86drm.h>

namespace Gpu {
namespace {

struct Device {
    std::string path;
    dev_t render = 0;
    dev_t primary = 0;
};

Device selected;
bool software = false;

bool hasDisplay()
{
    auto* name = std::getenv("WAYLAND_DISPLAY");
    if (!name || !*name)
        return false;
    std::string path = name;
    if (path.front() != '/') {
        auto* runtime = std::getenv("XDG_RUNTIME_DIR");
        if (!runtime || *runtime != '/')
            return false;
        path = std::string(runtime) + '/' + path;
    }
    struct stat info {};
    return stat(path.c_str(), &info) == 0 && S_ISSOCK(info.st_mode);
}

dev_t number(const char* path)
{
    struct stat info {};
    return path && stat(path, &info) == 0 && S_ISCHR(info.st_mode) ? info.st_rdev : 0;
}

Device compositor(const OloLaunch& launch)
{
    // Linear buffers (modifier zero) are valid. Ignore the implicit-layout
    // sentinel when checking whether this display offered any layouts.
    if (!launch.gpu_device || !launch.modifiers || !launch.modifier_count
        || std::none_of(launch.modifiers, launch.modifiers + launch.modifier_count,
            [](uint64_t modifier) { return modifier != DRM_FORMAT_MOD_INVALID; })
        || !hasDisplay())
        return {};

    // A card and its render node have different device numbers. libdrm
    // pairs them by bus address, including on systems with identical GPUs.
    drmDevicePtr raw = nullptr;
    if (drmGetDeviceFromDevId(launch.gpu_device, 0, &raw) < 0)
        return {};
    auto freeDevice = [](drmDevicePtr device) { drmFreeDevice(&device); };
    std::unique_ptr<drmDevice, decltype(freeDevice)> device(raw, freeDevice);
    if (!device || !(device->available_nodes & (1 << DRM_NODE_RENDER)))
        return {};
    auto* path = device->nodes[DRM_NODE_RENDER];
    if (!path)
        return {};
    auto render = number(path);
    auto primary = device->available_nodes & (1 << DRM_NODE_PRIMARY) ? number(device->nodes[DRM_NODE_PRIMARY]) : 0;
    if (!render || (launch.gpu_device != render && launch.gpu_device != primary))
        return {};

    int fd = open(path, O_RDWR | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0)
        return {};
    struct stat info {};
    bool valid = fstat(fd, &info) == 0 && S_ISCHR(info.st_mode) && info.st_rdev == render
        && drmGetNodeTypeFromFd(fd) == DRM_NODE_RENDER;
    close(fd);
    return valid ? Device { path, render, primary } : Device {};
}

}

bool select(const OloLaunch& launch)
{
    // The host allows an empty offer only for an explicit software launch.
    // Reject an incomplete or unusable hardware offer before CEF starts.
    software = !launch.modifier_count && !launch.gpu_device;
    selected = compositor(launch);
    return software || enabled();
}

void configure(CefRefPtr<CefCommandLine> line)
{
    if (software) {
        line->AppendSwitchWithValue("ozone-platform", "headless");
        line->AppendSwitch("disable-gpu");
        line->AppendSwitch("disable-accelerated-video-decode");
        return;
    }
    if (!enabled())
        return;

    // Ozone Wayland passes this node to its GPU process. The GL-EGL backend
    // of ANGLE uses the resulting GBM device for the native EGL display too.
    line->AppendSwitchWithValue("ozone-platform", "wayland");
    // These pages have no native Wayland window. Ozone's per-window
    // scale would replace the kit scale from GetScreenInfo with 1.
    auto disabled = line->GetSwitchValue("disable-features").ToString();
    if (!disabled.empty())
        disabled += ',';
    line->RemoveSwitch("disable-features");
    line->AppendSwitchWithValue("disable-features", disabled + "WaylandFractionalScaleV1");
    line->AppendSwitchWithValue("render-node-override", selected.path);
    line->AppendSwitchWithValue("use-angle", "gl-egl");
    line->AppendSwitch("disable-software-rasterizer");
    line->AppendSwitch("enable-gpu-rasterization");
}

bool enabled()
{
    return !selected.path.empty();
}

const std::string& renderNode()
{
    return selected.path;
}

bool matchesDisplay(EGLDisplay display)
{
    auto queryDisplay = reinterpret_cast<PFNEGLQUERYDISPLAYATTRIBEXTPROC>(eglGetProcAddress("eglQueryDisplayAttribEXT"));
    auto queryDevice = reinterpret_cast<PFNEGLQUERYDEVICESTRINGEXTPROC>(eglGetProcAddress("eglQueryDeviceStringEXT"));
    EGLAttrib value = 0;
    if (!enabled() || !queryDisplay || !queryDevice || !queryDisplay(display, EGL_DEVICE_EXT, &value) || !value)
        return false;
    auto device = reinterpret_cast<EGLDeviceEXT>(value);
    const char* extensions = queryDevice(device, EGL_EXTENSIONS);
    if (!extensions)
        return false;
    std::string_view names(extensions);
    if (names.find("EGL_MESA_device_software") != std::string_view::npos)
        return false;
    if (names.find("EGL_EXT_device_drm_render_node") != std::string_view::npos)
        return number(queryDevice(device, EGL_DRM_RENDER_NODE_FILE_EXT)) == selected.render;
    // Older drivers can return either node for EGL_DRM_DEVICE_FILE_EXT.
    if (names.find("EGL_EXT_device_drm") == std::string_view::npos)
        return false;
    auto node = number(queryDevice(device, EGL_DRM_DEVICE_FILE_EXT));
    return node && (node == selected.primary || node == selected.render);
}

}
