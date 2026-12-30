#pragma once

#include "include/cef_accessibility_handler.h"
#include "include/cef_browser.h"
#include <cstdint>
#include <map>
#include <nlohmann/json.hpp>
#include <string>

using Json = nlohmann::json;

class Document : public CefAccessibilityHandler {
public:
    void document(const Json&);
    void resetDocument();
    void OnAccessibilityTreeChange(CefRefPtr<CefValue>) override;
    void OnAccessibilityLocationChange(CefRefPtr<CefValue>) override;

private:
    class Observer;
    enum class Step { Frame, World, Install, Read, Act };
    struct Query {
        uint64_t request;
        Step step;
    };

    void changed();
    void reply(uint64_t request, bool accepted, std::string result = {});
    void issue(Query, const char* method, CefRefPtr<CefDictionaryValue> params);
    void result(int id, bool success, const void* bytes, size_t size);
    void expire(uint64_t request);
    void invoke(uint64_t request, int operation, int64_t node, const std::string& payload);

    CefRefPtr<CefRegistration> observation_;
    std::map<int, Query> pending_;
    std::string bridge_;
    bool watching_ = false;
    bool dirty_ = false;
};
