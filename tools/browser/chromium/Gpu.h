#pragma once

#include "Engine.h"
#include "include/cef_command_line.h"
#include <EGL/egl.h>
#include <string>

namespace Gpu {

// One worker runs one profile. Configure it before Chromium starts the GPU
// process, and use that same render node for the page's frame copies.
bool select(const OloLaunch&);
void configure(CefRefPtr<CefCommandLine>);
bool enabled();
const std::string& renderNode();
bool matchesDisplay(EGLDisplay);

}
