#pragma once

#include "include/base/cef_callback_forward.h"
#include "include/cef_registration.h"

class Theme {
public:
    Theme();
    ~Theme();
    void theme(bool navigation = false);
    void afterTheme(base::OnceClosure);
    void cancelFirstLoad();
    bool holdThemePaint();
    void cancelThemePaint();
    void refreshTheme();
    void endTheme();

private:
    class Palette;
    CefRefPtr<Palette> palette_;
    CefRefPtr<CefRegistration> themeObserver_;
};
