#pragma once

#include "include/cef_registration.h"
#include <nlohmann/json.hpp>

class Lifecycle {
public:
    Lifecycle();
    ~Lifecycle();
    void monitorLifecycle();
    void endLifecycle();
    void lifecycle(const nlohmann::json&);
    void wake();

private:
    class Monitor;
    CefRefPtr<Monitor> monitor_;
    CefRefPtr<CefRegistration> lifecycleObserver_;
};
